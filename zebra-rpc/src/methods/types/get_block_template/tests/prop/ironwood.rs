//! Shielded miner payouts during the FDLDF stream.

use proptest::prelude::*;
use zcash_keys::address::Address;
use zebra_chain::{
    amount::Amount, block::Height,
    parameters::subsidy::block_subsidy_with_parent_nsm_value_balance,
    serialization::ZcashDeserializeInto, transaction::Transaction,
};

use super::{active_height, check_coinbase, network, weights, MinerParams, TransactionTemplate};
use crate::config::mining::{default_miner_address, MinerAddressType};

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 4,
        max_shrink_iters: 4,
        ..ProptestConfig::default()
    })]

    /// A shielded miner receives the residual subsidy and net fees in Ironwood.
    #[test]
    fn fdldf_ironwood_coinbase(
        (range, height) in active_height(),
        (fdldf, deferred) in weights(),
        fees in 0_u64..100_000,
    ) {
        let _guard = zebra_test::init();

        let net = network(&range, fdldf, deferred);
        let height = Height(height);
        let parent_nsm = Amount::zero();

        let subsidy = block_subsidy_with_parent_nsm_value_balance(height, &net, parent_nsm)?;

        let miner = Address::decode(&net, default_miner_address(net.kind(), &MinerAddressType::Unified))
            .expect("the configured Unified miner address is valid for Regtest");
        let gross_fees = Amount::try_from(fees)?;

        let template = TransactionTemplate::new_coinbase_with_parent_pools(
            &net, height, &MinerParams::from(miner), gross_fees, Some(parent_nsm),
        )?;

        let coinbase: Transaction = template.data.as_ref().zcash_deserialize_into()?;

        let subsidy_zat = u64::from(subsidy);
        let miner_reward = subsidy_zat - subsidy_zat * fdldf / 100 - subsidy_zat * deferred / 100
            + fees - (fees * 3 / 5);

        prop_assert!(coinbase.has_ironwood_shielded_data());
        prop_assert!(!coinbase.has_orchard_shielded_data());
        prop_assert!(!coinbase.has_sapling_shielded_data());
        prop_assert!(coinbase.outputs().is_empty());
        prop_assert_eq!(
            coinbase.ironwood_value_balance().ironwood_amount().zatoshis(),
            -i64::try_from(miner_reward)?,
        );

        check_coinbase(&net, height, coinbase, subsidy, gross_fees)?;
    }
}
