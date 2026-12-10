//! Generated coinbase balance and lockbox deposit cases.

mod deposits;

use proptest::prelude::*;

use super::lockbox_network;
use crate::{
    amount::{Amount, DeferredPoolBalanceChange},
    block::Height,
    parameters::{
        subsidy::{miner_fees_are_valid, CoinbaseTransactionError, SubsidyError},
        NetworkUpgrade,
    },
    transaction::{LockTime, Transaction},
    transparent::{Input, Output, Script},
};

proptest! {
    /// The fee check accepts a miner payout of the residual subsidy plus claimable fees.
    #[test]
    fn fdldf_accepts_miner_reward(
        case in CoinbaseFeeCase::with_subsidy_and_fees((subsidies(), 0_u64..10_000)),
    ) {
        let _guard = zebra_test::init();

        prop_assert_eq!(case.verify_miner_fees_for_outputs(&[case.miner_reward()]), Ok(()));
    }

    /// Paying out the FDLDF deposit is invalid, including in a separate miner output.
    #[test]
    fn fdldf_rejects_miner_claim_on_deposit(
        // Every weight is at least 1%, so a subsidy of 100 guarantees a positive deposit.
        case in CoinbaseFeeCase::with_subsidy_and_fees((100_u64..1_000_000, 0_u64..10_000)),
    ) {
        let _guard = zebra_test::init();

        let reward = case.miner_reward();
        let deposit = case.fdldf_deposit();
        let invalid = Err(CoinbaseTransactionError::Subsidy(SubsidyError::InvalidMinerFees));

        prop_assert_eq!(case.verify_miner_fees_for_outputs(&[reward + deposit]), invalid.clone());
        prop_assert_eq!(case.verify_miner_fees_for_outputs(&[reward, deposit]), invalid);
    }

    /// The miner cannot claim the fees reserved for the NSM, even if they equal the FDLDF deposit.
    #[test]
    fn fdldf_rejects_miner_claim_on_removed_fees(
        case in CoinbaseFeeCase::with_subsidy_and_fees(prop_oneof![
            // At the scheduled 8% FDLDF weight, both amounts round down to one zatoshi.
            Just((13, 2)),
            (subsidies(), 2_u64..10_000),
        ]),
    ) {
        let _guard = zebra_test::init();

        prop_assert_eq!(
            case.verify_miner_fees_for_outputs(&[case.miner_reward() + case.removed_fees()]),
            Err(CoinbaseTransactionError::Subsidy(SubsidyError::InvalidMinerFees)),
        );
    }
}

#[derive(Clone, Debug)]
struct CoinbaseFeeCase {
    subsidy: u64,
    fees: u64,
    fdldf_weight: u64,
    deferred_weight: u64,
    height: Height,
}

impl CoinbaseFeeCase {
    fn with_subsidy_and_fees(
        subsidy_and_fees: impl Strategy<Value = (u64, u64)>,
    ) -> impl Strategy<Value = Self> {
        (subsidy_and_fees, weights(), 2_u32..20).prop_map(
            |((subsidy, fees), (fdldf_weight, deferred_weight), height)| Self {
                subsidy,
                fees,
                fdldf_weight,
                deferred_weight,
                height: Height(height),
            },
        )
    }

    fn miner_reward(&self) -> u64 {
        self.subsidy - self.fdldf_deposit() - self.deferred_deposit() + self.fees
            - self.removed_fees()
    }

    fn fdldf_deposit(&self) -> u64 {
        self.subsidy * self.fdldf_weight / 100
    }

    fn deferred_deposit(&self) -> u64 {
        self.subsidy * self.deferred_weight / 100
    }

    fn removed_fees(&self) -> u64 {
        self.fees * 3 / 5
    }

    fn verify_miner_fees_for_outputs(
        &self,
        values: &[u64],
    ) -> Result<(), CoinbaseTransactionError> {
        let outputs = values
            .iter()
            .map(|&value| {
                Output::new(
                    Amount::try_from(value)
                        .expect("generated outputs fit within the subsidy and fees"),
                    Script::new(&[0x51]),
                )
            })
            .collect();

        let coinbase = Transaction::test_v5(
            NetworkUpgrade::Nu8,
            vec![Input::Coinbase {
                height: self.height,
                data: vec![0],
                sequence: u32::MAX,
            }],
            outputs,
            LockTime::unlocked(),
            self.height,
        );

        miner_fees_are_valid(
            &coinbase,
            self.height,
            self.fees.try_into()?,
            self.subsidy.try_into()?,
            DeferredPoolBalanceChange::new(self.deferred_deposit().try_into()?),
            &lockbox_network(self.fdldf_weight, self.deferred_weight),
        )
    }
}

fn subsidies() -> impl Strategy<Value = u64> {
    prop_oneof![0_u64..100, 100_u64..1_000_000]
}

/// Generates valid lockbox weights while reserving part of the subsidy for the miner.
fn weights() -> impl Strategy<Value = (u64, u64)> {
    prop_oneof![
        Just((8, 12)),
        (1_u64..99).prop_flat_map(|fdldf| (Just(fdldf), 1..100 - fdldf)),
    ]
}
