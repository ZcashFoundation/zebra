//! Coinbase template properties for the FDLDF funding stream.

mod deposits;
mod handoff;
mod ironwood;

use std::ops::Range;

use proptest::prelude::*;
use zcash_keys::address::Address;
use zcash_transparent::address::TransparentAddress;
use zebra_chain::{
    amount::{Amount, NonNegative},
    block::{genesis::regtest_genesis_block, Block, Height},
    parameters::{
        subsidy::{
            block_subsidy_with_parent_nsm_value_balance, miner_fees_are_valid, subsidy_is_valid,
            CoinbaseTransactionError,
            FundingStreamReceiver::{Deferred, FutureDevAndLegalDefenseFund, MajorGrants},
        },
        testnet::{
            ConfiguredActivationHeights, ConfiguredFundingStreamRecipient,
            ConfiguredFundingStreams, RegtestParameters,
        },
        Network, NetworkKind,
    },
    serialization::ZcashDeserializeInto,
    transaction::Transaction,
    transparent,
};

use super::{MinerParams, TransactionTemplate};

proptest! {
    /// A template reserves both lockbox shares throughout the active Regtest range.
    #[test]
    fn fdldf_active_coinbase(
        (range, height) in active_height(),
        (fdldf, deferred) in weights(),
    ) {
        let _guard = zebra_test::init();

        let net = network(&range, fdldf, deferred);
        let height = Height(height);
        let parent_nsm = Amount::zero();

        let subsidy = block_subsidy_with_parent_nsm_value_balance(height, &net, parent_nsm)?;
        let miner_public_key_hash = [7; 20];
        let miner = MinerParams::from(Address::from(TransparentAddress::PublicKeyHash(
            miner_public_key_hash,
        )));

        let template = TransactionTemplate::new_coinbase_with_parent_pools(
            &net, height, &miner, Amount::zero(), Some(parent_nsm),
        )?;

        let coinbase: Transaction = template.data.as_ref().zcash_deserialize_into()?;
        let outputs = coinbase.outputs();

        prop_assert_eq!(outputs.len(), 1);

        let expected_address =
            transparent::Address::from_pub_key_hash(net.t_addr_kind(), miner_public_key_hash);

        prop_assert_eq!(outputs[0].address(&net), Some(expected_address));

        let subsidy_zat = u64::from(subsidy);
        let deposit = |numerator| subsidy_zat * numerator / 100_u64;

        prop_assert_eq!(
            u64::from(outputs[0].value()),
            subsidy_zat - deposit(fdldf) - deposit(deferred),
        );

        check_coinbase(&net, height, coinbase, subsidy, Amount::zero())?;
    }
}

/// Samples both ends of the active period as well as arbitrary active heights.
fn active_height() -> impl Strategy<Value = (Range<u32>, u32)> {
    funding_period().prop_flat_map(|range| {
        let height = prop_oneof![Just(range.start), Just(range.end - 1), range.clone()];
        (Just(range), height)
    })
}

/// Generates a funding period after NU7 and before the first Regtest halving.
fn funding_period() -> impl Strategy<Value = Range<u32>> {
    (2_u32..=32, 1_u32..=32).prop_map(|(start, length)| start..start + length)
}

/// Generates two positive funding weights that leave a share for the miner.
fn weights() -> impl Strategy<Value = (u64, u64)> {
    prop_oneof![
        Just((8, 12)),
        (1_u64..99).prop_flat_map(|fdldf| (Just(fdldf), 1..100 - fdldf)),
    ]
}

/// Builds adjacent Regtest schedules with Deferred continuing across the NU8 handoff.
fn network(range: &Range<u32>, fdldf: u64, deferred: u64) -> Network {
    Network::new_regtest(handoff_parameters(range, fdldf, deferred))
}

fn handoff_parameters(range: &Range<u32>, fdldf: u64, deferred: u64) -> RegtestParameters {
    let deferred = ConfiguredFundingStreamRecipient {
        numerator: deferred,
        ..ConfiguredFundingStreamRecipient::new_for(Deferred)
    };

    RegtestParameters {
        activation_heights: ConfiguredActivationHeights {
            nu7: Some(1),
            nu8: Some(range.start),
            ..Default::default()
        },
        funding_streams: Some(vec![
            ConfiguredFundingStreams {
                height_range: Some(Height(range.start - 1)..Height(range.start)),
                recipients: Some(vec![
                    ConfiguredFundingStreamRecipient {
                        receiver: MajorGrants,
                        numerator: fdldf,
                        addresses: Some(vec![zcg_address().to_string()]),
                    },
                    deferred.clone(),
                ]),
            },
            ConfiguredFundingStreams {
                height_range: Some(Height(range.start)..Height(range.end)),
                recipients: Some(vec![
                    ConfiguredFundingStreamRecipient {
                        numerator: fdldf,
                        ..ConfiguredFundingStreamRecipient::new_for(FutureDevAndLegalDefenseFund)
                    },
                    deferred,
                ]),
            },
        ]),
        ..Default::default()
    }
}

/// The transparent recipient of the ZCG share before the handoff.
fn zcg_address() -> transparent::Address {
    transparent::Address::from_script_hash(NetworkKind::Testnet, [9; 20])
}

/// Verifies the decoded template using the production subsidy and fee checks.
fn check_coinbase(
    network: &Network,
    height: Height,
    coinbase: Transaction,
    subsidy: Amount<NonNegative>,
    fees: Amount<NonNegative>,
) -> Result<(), CoinbaseTransactionError> {
    let block = Block {
        header: regtest_genesis_block().header.clone(),
        transactions: vec![coinbase.into()],
    };

    let deferred_change = subsidy_is_valid(&block, network, subsidy)?;

    miner_fees_are_valid(
        &block.transactions[0],
        height,
        fees,
        subsidy,
        deferred_change,
        network,
    )
}
