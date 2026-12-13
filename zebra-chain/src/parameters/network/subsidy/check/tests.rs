//! Property tests for the FDLDF coinbase checks.

mod prop;

use super::*;
use crate::parameters::testnet::{
    ConfiguredActivationHeights, ConfiguredFundingStreamRecipient, ConfiguredFundingStreams,
    RegtestParameters,
};

/// A Regtest network with only the two lockbox streams in its NU8 funding schedule.
fn lockbox_network(fdldf: u64, deferred: u64) -> Network {
    let recipient = |receiver, numerator| ConfiguredFundingStreamRecipient {
        receiver,
        numerator,
        addresses: None,
    };

    Network::new_regtest(RegtestParameters {
        activation_heights: ConfiguredActivationHeights {
            nu7: Some(1),
            nu8: Some(2),
            ..Default::default()
        },
        funding_streams: Some(vec![ConfiguredFundingStreams {
            height_range: Some(Height(2)..Height(20)),
            recipients: Some(vec![
                recipient(FundingStreamReceiver::Deferred, deferred),
                recipient(FundingStreamReceiver::FutureDevAndLegalDefenseFund, fdldf),
            ]),
        }]),
        ..Default::default()
    })
}
