//! NU8 funding stream schedule tests.

mod prop;
mod vectors;

use std::{collections::HashMap, ops::Range};

use proptest::prelude::*;

use crate::parameters::subsidy::FundingStreamReceiver;
use crate::{
    amount::{Amount, NonNegative, MAX_MONEY},
    block::Height,
    parameters::{
        constants::activation_heights::testnet,
        subsidy::{
            funding_stream_address, funding_stream_address_period, funding_stream_values,
            FundingStreamReceiver::{
                Deferred, Ecc, FutureDevAndLegalDefenseFund, MajorGrants, ZcashFoundation,
            },
        },
        testnet::{
            ConfiguredActivationHeights, ConfiguredFundingStreamRecipient,
            ConfiguredFundingStreams, Parameters,
        },
        Network, NetworkKind,
    },
    tests::partition_total,
    transparent::Address,
};

/// Checks schedule membership as well as amounts, including zero-valued shares.
fn check_handoff(
    network: &Network,
    height: Height,
    subsidy: Amount<NonNegative>,
    expected: &HashMap<FundingStreamReceiver, i64>,
) {
    let streams = network.funding_streams(height).unwrap();

    assert!(streams.recipient(MajorGrants).is_none());
    assert!(streams.recipient(FutureDevAndLegalDefenseFund).is_some());

    let actual = funding_stream_values(height, network, subsidy)
        .unwrap()
        .into_iter()
        .map(|(receiver, value)| (receiver, value.zatoshis()))
        .collect::<HashMap<_, _>>();

    assert_eq!(&actual, expected);
    assert_eq!(
        funding_stream_address(height, network, FutureDevAndLegalDefenseFund),
        None
    );
}

/// A custom funding schedule with NU8 strictly inside its height range.
#[derive(Clone, Debug)]
struct HandoffCase {
    funding_stream_start: u32,
    funding_stream_end: u32,
    nu8_activation: u32,
    numerators: [u64; 4],
    subsidy: Amount<NonNegative>,
}

impl Arbitrary for HandoffCase {
    type Parameters = ();
    type Strategy = BoxedStrategy<Self>;

    fn arbitrary_with(_: Self::Parameters) -> Self::Strategy {
        // Bound each entry's length to keep the test address lists small.
        let max_entry_blocks = u32::from(u16::MAX);
        let heights = (
            testnet::NU7.0..=Height::MAX_AS_U32 - 2 * max_entry_blocks,
            1..=max_entry_blocks,
            1..=max_entry_blocks,
        );

        let subsidy_weights = prop_oneof![Just(100_i64), 0_i64..=100]
            .prop_flat_map(|total| partition_total(total, 4));

        (heights, subsidy_weights, 1..=MAX_MONEY / 100)
            .prop_map(
                |((funding_stream_start, zcg_blocks, fdldf_blocks), subsidy_weights, subsidy)| {
                    let nu8_activation = funding_stream_start + zcg_blocks;
                    let funding_stream_end = nu8_activation + fdldf_blocks;

                    let subsidy_weights: [i64; 4] = subsidy_weights
                        .try_into()
                        .expect("four receivers were requested");

                    HandoffCase {
                        funding_stream_start,
                        funding_stream_end,
                        nu8_activation,
                        numerators: subsidy_weights
                            .map(|n| u64::try_from(n).expect("subsidy weights are nonnegative")),
                        subsidy: subsidy
                            .try_into()
                            .expect("the supplied subsidy is within MAX_MONEY"),
                    }
                },
            )
            .boxed()
    }
}

impl HandoffCase {
    /// Builds a baseline with a single ZCG entry.
    fn zcg_network(&self) -> Network {
        Self::network(
            None,
            vec![self.stream(
                self.funding_stream_start..self.funding_stream_end,
                MajorGrants,
            )],
        )
    }

    /// Configures adjacent ZCG and FDLDF entries with a shared boundary at NU8.
    fn handoff_network(&self) -> Network {
        Self::network(
            Some(self.nu8_activation),
            vec![
                self.stream(self.funding_stream_start..self.nu8_activation, MajorGrants),
                self.stream(
                    self.nu8_activation..self.funding_stream_end,
                    FutureDevAndLegalDefenseFund,
                ),
            ],
        )
    }

    /// Gives each addressed recipient a distinct address for each period of the original schedule.
    fn stream(
        &self,
        range: Range<u32>,
        receiver: FundingStreamReceiver,
    ) -> ConfiguredFundingStreams {
        let testnet = Network::new_default_testnet();
        let first_period = funding_stream_address_period(Height(range.start), &testnet)
            - funding_stream_address_period(Height(self.funding_stream_start), &testnet);
        let first_period =
            u8::try_from(first_period).expect("the fixture spans at most three periods");

        let recipients = [receiver, Deferred, Ecc, ZcashFoundation]
            .into_iter()
            .zip(self.numerators)
            .enumerate()
            .map(|(index, (receiver, numerator))| {
                let addresses = receiver.requires_address().then(|| {
                    (first_period..3)
                        .map(|period| {
                            let mut hash = [period; 20];

                            hash[0] = u8::try_from(index).expect("four recipients fit in a byte");

                            Address::from_pub_key_hash(NetworkKind::Testnet, hash).to_string()
                        })
                        .collect()
                });

                ConfiguredFundingStreamRecipient {
                    receiver,
                    numerator,
                    addresses,
                }
            })
            .collect();

        ConfiguredFundingStreams {
            height_range: Some(Height(range.start)..Height(range.end)),
            recipients: Some(recipients),
        }
    }

    /// Constructs a custom Testnet from the supplied funding schedule.
    fn network(nu8: Option<u32>, streams: Vec<ConfiguredFundingStreams>) -> Network {
        Parameters::build()
            .with_activation_heights(Self::activation_heights(testnet::NU7.0, nu8))
            .unwrap()
            .with_funding_streams(streams)
            .to_network()
            .unwrap()
    }

    /// Overrides the NU7 and NU8 heights on the default Testnet schedule.
    fn activation_heights(nu7: u32, nu8: Option<u32>) -> ConfiguredActivationHeights {
        ConfiguredActivationHeights {
            nu7: Some(nu7),
            nu8,
            ..Network::new_default_testnet().activation_list().into()
        }
    }
}
