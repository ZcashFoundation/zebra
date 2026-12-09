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
