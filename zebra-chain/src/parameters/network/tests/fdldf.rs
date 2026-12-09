//! Properties for the Future Dev and Legal Defense Fund funding stream.

use std::collections::HashMap;

use proptest::prelude::*;
use serde_json::json;

use crate::parameters::subsidy::FundingStreamReceiver::{
    Deferred, Ecc, FutureDevAndLegalDefenseFund, MajorGrants, ZcashFoundation,
};
use crate::{
    block::Height,
    parameters::{
        subsidy::{
            funding_stream_address, FundingStreamReceiver, FundingStreamRecipient, FundingStreams,
        },
        testnet::{ConfiguredFundingStreams, Parameters, RegtestParameters},
        Network, NetworkKind,
    },
    transparent::Address,
};

proptest! {
    /// Both custom network configurations preserve an explicitly addressless recipient.
    #[test]
    fn configured_fdldf(
        network_kind in prop_oneof![Just(NetworkKind::Regtest), Just(NetworkKind::Testnet)],
        (start_height, block_count, numerator) in stream_parameters(),
    ) {
        let _guard = zebra_test::init();

        let config = lockbox_config(start_height, block_count, numerator);

        let network = match network_kind {
            NetworkKind::Regtest => Network::new_regtest(RegtestParameters {
                funding_streams: Some(vec![config]),
                ..Default::default()
            }),
            NetworkKind::Testnet => Parameters::build()
                .with_funding_streams(vec![config])
                .to_network()?,
            NetworkKind::Mainnet => {
                unreachable!("the strategy generates only configurable networks")
            }
        };

        let end = start_height + block_count;
        for height in [start_height, end - 1] {
            let streams = network.funding_streams(Height(height)).unwrap();

            prop_assert_eq!(streams.recipients().len(), 1);

            let (receiver, recipient) = streams.recipients().iter().next().unwrap();

            prop_assert_eq!(serde_json::to_value(receiver)?, "FutureDevAndLegalDefenseFund");
            prop_assert_eq!(recipient.numerator(), numerator);
            prop_assert!(recipient.addresses().is_empty());
        }

        prop_assert!(network.funding_streams(Height(end)).is_none());
    }

    /// Every active block credits the lockbox without a transparent payout address.
    #[test]
    fn fdldf_address_lookup(
        (config, height) in stream_parameters().prop_flat_map(|(start, count, numerator)| {
            let end = start + count;
            (
                Just(lockbox_config(start, count, numerator)),
                prop_oneof![Just(start), Just(end - 1), start..end],
            )
        })
    ) {
        let _guard = zebra_test::init();

        let network = Parameters::build().with_funding_streams(vec![config]).to_network()?;
        let height = Height(height);
        let receiver = FundingStreamReceiver::FutureDevAndLegalDefenseFund;

        prop_assert!(network.funding_streams(height).unwrap().recipient(receiver).is_some());

        prop_assert_eq!(funding_stream_address(height, &network, receiver), None);
    }

    /// Extending addresses preserves absent receivers and both lockboxes.
    #[test]
    fn fdldf_address_extension(
        addresses in prop::array::uniform3(prop::collection::vec(any::<Address>(), 0..=8)),
        target_extra_addresses in 0_usize..=16,
    ) {
        let _guard = zebra_test::init();

        let stream_addresses = [Ecc, ZcashFoundation, MajorGrants]
            .into_iter()
            .zip(&addresses);
        let target_length = addresses.iter().map(Vec::len).max().unwrap() + target_extra_addresses;

        let mut recipients = stream_addresses
            .clone()
            .filter(|(_, original)| !original.is_empty())
            .map(|(receiver, original)| (receiver, FundingStreamRecipient::new(1, original)))
            .collect::<HashMap<_, _>>();
        for receiver in [Deferred, FutureDevAndLegalDefenseFund] {
            recipients.insert(receiver, FundingStreamRecipient::new::<[&str; 0], _>(1, []));
        }
        let mut streams = FundingStreams::new(Height(1)..Height(2), recipients);

        streams.extend_recipient_addresses(target_length);

        for (receiver, original) in stream_addresses {
            let recipient = streams.recipient(receiver);

            if original.is_empty() {
                prop_assert!(recipient.is_none());
            } else {
                let extended = recipient.unwrap().addresses();

                prop_assert_eq!(extended.len(), target_length);

                for (index, address) in extended.iter().enumerate() {
                    prop_assert_eq!(address, &original[index % original.len()]);
                }
            }
        }

        for receiver in [Deferred, FutureDevAndLegalDefenseFund] {
            prop_assert!(streams.recipient(receiver).unwrap().addresses().is_empty());
        }
    }
}

/// Generates a nonempty range and any valid single-recipient share.
fn stream_parameters() -> impl Strategy<Value = (u32, u32, u64)> {
    (
        0..=Height::MAX_AS_U32 - 1_024,
        1_u32..=1_024,
        prop_oneof![Just(8), 0_u64..=100],
    )
}

/// Exercises the receiver spelling accepted in network configuration.
fn lockbox_config(start_height: u32, block_count: u32, numerator: u64) -> ConfiguredFundingStreams {
    serde_json::from_value(json!({
        "height_range": {
            "start": start_height,
            "end": start_height + block_count
        },
        "recipients": [{
            "receiver": "FutureDevAndLegalDefenseFund",
            "numerator": numerator,
            "addresses": []
        }]
    }))
    .expect("valid lockbox funding stream configuration")
}
