//! Lockbox deposits on the wire at activation and expiry.

use proptest::prelude::*;
use zcash_keys::address::Address;
use zcash_transparent::address::TransparentAddress;
use zebra_chain::{
    amount::Amount, block::Height,
    parameters::subsidy::block_subsidy_with_parent_nsm_value_balance,
    serialization::ZcashDeserializeInto, transaction::Transaction,
};

use super::{check_coinbase, funding_period, network, weights, MinerParams, TransactionTemplate};

proptest! {
    /// The template encodes each scheduled deposit at activation and an empty list at expiry.
    #[test]
    fn fdldf_template_deposits(
        range in funding_period(),
        (fdldf, deferred) in weights(),
    ) {
        let _guard = zebra_test::init();

        let net = network(&range, fdldf, deferred);
        let miner = MinerParams::from(Address::from(TransparentAddress::PublicKeyHash([7; 20])));
        let parent_nsm = Amount::zero();

        for height in [Height(range.start), Height(range.end)] {
            let subsidy = block_subsidy_with_parent_nsm_value_balance(height, &net, parent_nsm)?;
            let template = TransactionTemplate::new_coinbase_with_parent_pools(
                &net,
                height,
                &miner,
                Amount::zero(),
                Some(parent_nsm),
            )?;

            let coinbase: Transaction = template.data.as_ref().zcash_deserialize_into()?;
            let bundle = coinbase
                .coinbase_bundle()
                .expect("NU8 templates contain a v7 coinbase");

            let deposits: Vec<_> = bundle
                .lockbox_deposits()
                .iter()
                .map(|(id, value)| (id.to_u64(), u64::from(*value)))
                .collect();

            let expected = if height == Height(range.start) {
                vec![
                    (0, u64::from(subsidy) * deferred / 100),
                    (1, u64::from(subsidy) * fdldf / 100),
                ]
            } else {
                vec![]
            };

            prop_assert_eq!(deposits, expected);

            check_coinbase(&net, height, coinbase, subsidy, Amount::zero())?;
        }
    }
}
