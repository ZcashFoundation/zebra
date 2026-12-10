//! Properties of the v7 coinbase lockbox deposit list.

use proptest::prelude::*;
use zcash_primitives::transaction::zip248::{CoinbaseBundle, LockboxId};
use zcash_protocol::value::Zatoshis;

use super::super::{lockbox_network, stated_subsidy_and_lockbox_deposits_are_valid};
use crate::{
    amount::Amount,
    block::Height,
    parameters::{
        subsidy::{CoinbaseTransactionError, SubsidyError},
        Network,
    },
};

proptest! {
    /// Both scheduled deposits are accepted at their registered IDs.
    #[test]
    fn fdldf_scheduled_deposits(height in 2_u32..20, (subsidy, fdldf, deferred) in allocations()) {
        let _guard = zebra_test::init();

        let network = lockbox_network(fdldf, deferred);
        let deposits = [(0, subsidy * deferred / 100), (1, subsidy * fdldf / 100)];

        prop_assert_eq!(
            verify_lockbox_deposits(&network, height, subsidy, &deposits),
            Ok(())
        );
    }

    /// Omitting an active FDLDF deposit is rejected even when Deferred is exactly right.
    #[test]
    fn fdldf_missing_deposit(height in 2_u32..20, (subsidy, fdldf, deferred) in allocations()) {
        let _guard = zebra_test::init();

        let network = lockbox_network(fdldf, deferred);
        let deposits = [(0, subsidy * deferred / 100)];

        prop_assert_eq!(
            verify_lockbox_deposits(&network, height, subsidy, &deposits),
            Err(CoinbaseTransactionError::Subsidy(SubsidyError::CoinbaseLockboxDepositsMismatch))
        );
    }

    /// Moving value between lockboxes is rejected even though the total deposit is correct.
    #[test]
    fn fdldf_redistributed_deposits(
        height in 2_u32..20,
        ((subsidy, fdldf, deferred), transfer) in allocations().prop_flat_map(|case| {
            let (subsidy, _, deferred) = case;
            (Just(case), 1..subsidy * deferred / 100)
        }),
    ) {
        let _guard = zebra_test::init();

        let network = lockbox_network(fdldf, deferred);
        let deposits = [
            (0, subsidy * deferred / 100 - transfer),
            (1, subsidy * fdldf / 100 + transfer),
        ];

        prop_assert_eq!(
            verify_lockbox_deposits(&network, height, subsidy, &deposits),
            Err(CoinbaseTransactionError::Subsidy(SubsidyError::CoinbaseLockboxDepositsMismatch))
        );
    }
}

/// A subsidy and two positive weights with at least two zatoshis in each deposit.
fn allocations() -> impl Strategy<Value = (u64, u64, u64)> {
    (200_u64..1_000_000, 1_u64..99)
        .prop_flat_map(|(subsidy, fdldf)| (Just(subsidy), Just(fdldf), 1..100 - fdldf))
}

/// Checks independently constructed deposit entries against the two configured recipients.
fn verify_lockbox_deposits(
    network: &Network,
    height: u32,
    subsidy: u64,
    deposits: &[(u64, u64)],
) -> Result<(), CoinbaseTransactionError> {
    stated_subsidy_and_lockbox_deposits_are_valid(
        &coinbase_bundle(height, subsidy, deposits),
        Height(height),
        network,
        Amount::try_from(subsidy)?,
    )
}

/// Constructs a well-formed v7 coinbase bundle from bounded test inputs.
fn coinbase_bundle(height: u32, subsidy: u64, deposits: &[(u64, u64)]) -> CoinbaseBundle {
    let deposits = deposits
        .iter()
        .map(|&(id, value)| {
            (
                LockboxId::new(id).expect("the test uses registered lockbox IDs"),
                Zatoshis::from_u64(value).expect("the generated deposit fits in the subsidy"),
            )
        })
        .collect();

    CoinbaseBundle::from_parts(
        height.into(),
        Zatoshis::from_u64(subsidy).expect("the test bounds the subsidy"),
        deposits,
        Vec::new(),
        None,
    )
    .expect("the generated list is sorted, positive and within the subsidy")
}
