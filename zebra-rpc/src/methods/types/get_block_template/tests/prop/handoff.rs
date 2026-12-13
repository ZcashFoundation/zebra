//! Regtest coinbase templates at the NU8 funding stream handoff.

use proptest::prelude::*;
use zcash_keys::address::Address;
use zcash_transparent::address::TransparentAddress;
use zebra_chain::{
    amount::Amount,
    block::Height,
    parameters::{
        subsidy::{additional_block_subsidy, scheduled_block_subsidy},
        testnet::RegtestParameters,
        Network,
    },
    serialization::ZcashDeserializeInto,
    transaction::Transaction,
};

use super::{
    check_coinbase, funding_period, handoff_parameters, weights, zcg_address, MinerParams,
    TransactionTemplate,
};

proptest! {
    /// The last ZCG payout and first FDLDF deposit occur in consecutive Regtest coinbases.
    #[test]
    fn fdldf_replaces_zcg_at_activation(
        range in funding_period(),
        (share, deferred) in weights(),
        // Include cases where reissuance changes even a 1% deposit after rounding.
        reserve in prop_oneof![Just(0_u64), 1_000_000_u64..=1_000_000_000],
    ) {
        let _guard = zebra_test::init();

        let activation = Height(range.start);
        let reserve = Amount::try_from(reserve)?;
        let net = Network::new_regtest(RegtestParameters {
            initial_nsm_value_balance: Some(reserve),
            nsm_reissuance_height: Some(activation),
            ..handoff_parameters(&range, share, deferred)
        });
        let miner = MinerParams::from(Address::from(TransparentAddress::PublicKeyHash([7; 20])));

        for height in [Height(range.start - 1), activation] {
            // With zero fees, the NU7 seed is intact when reissuance starts at NU8.
            let scheduled = scheduled_block_subsidy(height, &net)?;
            let (parent_nsm, subsidy) = if height < activation {
                (None, scheduled)
            } else {
                let reissued = additional_block_subsidy(height, &net, reserve);
                (Some(reserve), (scheduled + reissued)?)
            };

            let template = TransactionTemplate::new_coinbase_with_parent_pools(
                &net, height, &miner, Amount::zero(), parent_nsm,
            )?;

            let coinbase: Transaction = template.data.as_ref().zcash_deserialize_into()?;
            let zcg_payouts: Vec<_> = coinbase
                .outputs()
                .iter()
                .filter(|output| output.address(&net) == Some(zcg_address()))
                .map(|output| u64::from(output.value()))
                .collect();
            let expected_share = u64::from(subsidy) * share / 100;

            if height < activation {
                prop_assert_eq!(zcg_payouts, vec![expected_share]);
                prop_assert!(coinbase.coinbase_bundle().is_none());
            } else {
                prop_assert!(zcg_payouts.is_empty());
                if !reserve.is_zero() {
                    prop_assert!(expected_share > u64::from(scheduled) * share / 100);
                }

                let bundle = coinbase
                    .coinbase_bundle()
                    .expect("NU8 templates contain a v7 coinbase");
                let deposits: Vec<_> = bundle
                    .lockbox_deposits()
                    .iter()
                    .map(|(id, value)| (id.to_u64(), u64::from(*value)))
                    .collect();

                prop_assert_eq!(
                    deposits,
                    vec![(0, u64::from(subsidy) * deferred / 100), (1, expected_share)],
                );
            }

            check_coinbase(&net, height, coinbase, subsidy, Amount::zero())?;
        }
    }
}
