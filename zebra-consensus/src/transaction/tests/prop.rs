//! Randomised property tests for transaction verification.

use std::{collections::HashMap, sync::Arc};

use chrono::{DateTime, Duration, Utc};
use proptest::{collection::vec, prelude::*};
use tower::{buffer::Buffer, ServiceExt};

use zebra_chain::{
    amount::Amount,
    block,
    parameters::{Network, NetworkUpgrade, ShieldedPoolFreezes},
    serialization::{
        arbitrary::{datetime_full, datetime_u32},
        DateTime32,
    },
    transaction::{LockTime, Transaction, UnminedTx},
    transparent,
};
use zebra_state as zs;

use crate::{error::TransactionError, transaction, BoxError};

use super::mock_transparent_transfer;

/// The maximum number of transparent inputs to include in a mock transaction.
const MAX_TRANSPARENT_INPUTS: usize = 10;

/// The value of each UTXO spent by a mock transaction that must pay a mempool fee.
///
/// Every mock transfer creates an output worth 1 zatoshi, so each input contributes
/// `MEMPOOL_FUNDED_INPUT_VALUE - 1` zatoshis of miner fee. This is far above the ZIP-317
/// conventional fee for the number of logical actions these transactions have, so
/// `zip317::mempool_checks()` accepts them.
const MEMPOOL_FUNDED_INPUT_VALUE: i64 = 100_000;

proptest! {
    /// Test if a transaction that has a zero value as the lock time is always unlocked.
    #[test]
    fn zero_lock_time_is_always_unlocked(
        (network, block_height) in sapling_onwards_strategy(),
        block_time in datetime_full(),
        relative_source_fund_heights in vec(0.0..1.0, 1..=MAX_TRANSPARENT_INPUTS),
        transaction_version in 4_u8..=5,
    ) {
        let _init_guard = zebra_test::init();

        let zero_lock_time = LockTime::Height(block::Height(0));

        let (transaction, known_utxos) = mock_transparent_transaction(
            &network,
            block_height,
            relative_source_fund_heights,
            transaction_version,
            zero_lock_time,
        );

        let transaction_id = transaction.unmined_id();

        let result = validate(transaction, block_height, block_time, known_utxos, network);

        prop_assert!(
            result.is_ok(),
            "Unexpected validation error: {}",
            result.unwrap_err()
        );
        prop_assert_eq!(result.unwrap().tx_id, transaction_id);
    }

    /// Test if having [`u32::MAX`] as the sequence number of all inputs disables the lock time.
    #[test]
    fn lock_time_is_ignored_because_of_sequence_numbers(
        (network, block_height) in sapling_onwards_strategy(),
        block_time in datetime_full(),
        relative_source_fund_heights in vec(0.0..1.0, 1..=MAX_TRANSPARENT_INPUTS),
        transaction_version in 4_u8..=5,
        lock_time in any::<LockTime>(),
    ) {
        let _init_guard = zebra_test::init();

        let (transaction, known_utxos) = mock_transparent_transaction(
            &network,
            block_height,
            relative_source_fund_heights,
            transaction_version,
            lock_time,
        );

        let mut inputs = transaction.inputs();
        for input in &mut inputs {
            input.set_sequence(u32::MAX);
        }
        let transaction = transaction.with_transparent_inputs(inputs);

        let transaction_id = transaction.unmined_id();

        let result = validate(transaction, block_height, block_time, known_utxos, network);

        prop_assert!(
            result.is_ok(),
            "Unexpected validation error: {}",
            result.unwrap_err()
        );
        prop_assert_eq!(result.unwrap().tx_id, transaction_id);
    }

    /// Test if a transaction locked at a certain block height is rejected.
    #[test]
    fn transaction_is_rejected_based_on_lock_height(
        (network, block_height) in sapling_onwards_strategy(),
        block_time in datetime_full(),
        relative_source_fund_heights in vec(0.0..1.0, 1..=MAX_TRANSPARENT_INPUTS),
        transaction_version in 4_u8..=5,
        relative_unlock_height in 0.0..1.0,
    ) {
        let _init_guard = zebra_test::init();

        // Cap at MAX_EXPIRY_HEIGHT (499999999): lock time heights >= 500000000
        // are indistinguishable from timestamps after u32 round-trip storage.
        let unlock_height = scale_block_height(
            block_height,
            block::Height::MAX_EXPIRY_HEIGHT,
            relative_unlock_height,
        );
        let lock_time = LockTime::Height(unlock_height);

        let (transaction, known_utxos) = mock_transparent_transaction(
            &network,
            block_height,
            relative_source_fund_heights,
            transaction_version,
            lock_time,
        );

        let result = validate(transaction, block_height, block_time, known_utxos, network);

        prop_assert_eq!(
            result,
            Err(TransactionError::LockedUntilAfterBlockHeight(unlock_height))
        );
    }

    /// Test if a transaction locked at a certain block time is rejected.
    #[test]
    fn transaction_is_rejected_based_on_lock_time(
        (network, block_height) in sapling_onwards_strategy(),
        first_datetime in datetime_u32(),
        second_datetime in datetime_u32(),
        relative_source_fund_heights in vec(0.0..1.0, 1..=MAX_TRANSPARENT_INPUTS),
        transaction_version in 4_u8..=5,
    ) {
        let _init_guard = zebra_test::init();

        let (unlock_time, block_time) = if first_datetime >= second_datetime {
            (first_datetime, second_datetime)
        } else {
            (second_datetime, first_datetime)
        };

        // Lock time timestamps < 500_000_000 seconds are stored as u32 values that
        // are reinterpreted as block heights on round-trip. Skip those cases.
        prop_assume!(unlock_time.timestamp() >= 500_000_000);

        let (transaction, known_utxos) = mock_transparent_transaction(
            &network,
            block_height,
            relative_source_fund_heights,
            transaction_version,
            LockTime::Time(unlock_time),
        );

        let result = validate(transaction, block_height, block_time, known_utxos, network);

        prop_assert_eq!(
            result,
            Err(TransactionError::LockedUntilAfterBlockTime(unlock_time))
        );
    }

    /// Test if a transaction unlocked at an earlier block time is accepted.
    #[test]
    fn transaction_with_lock_height_is_accepted(
        (network, block_height) in sapling_onwards_strategy(),
        block_time in datetime_full(),
        relative_source_fund_heights in vec(0.0..1.0, 1..=MAX_TRANSPARENT_INPUTS),
        transaction_version in 4_u8..=5,
        relative_unlock_height in 0.0..1.0,
    ) {
        let _init_guard = zebra_test::init();

        // Because `scale_block_height` uses the range `[min, max)`, with `max` being
        // non-inclusive, we have to use `block_height + 1` as the upper bound in order to test
        // verifying at a block height equal to the lock height.
        let exclusive_max_height = block::Height(block_height.0 + 1);
        let unlock_height = scale_block_height(None, exclusive_max_height, relative_unlock_height);
        let lock_time = LockTime::Height(unlock_height);

        let (transaction, known_utxos) = mock_transparent_transaction(
            &network,
            block_height,
            relative_source_fund_heights,
            transaction_version,
            lock_time,
        );

        let transaction_id = transaction.unmined_id();

        let result = validate(transaction, block_height, block_time, known_utxos, network);

        prop_assert!(
            result.is_ok(),
            "Unexpected validation error: {}",
            result.unwrap_err()
        );
        prop_assert_eq!(result.unwrap().tx_id, transaction_id);
    }

    /// Test if transaction unlocked at a previous block time is accepted.
    #[test]
    fn transaction_with_lock_time_is_accepted(
        (network, block_height) in sapling_onwards_strategy(),
        first_datetime in datetime_u32(),
        second_datetime in datetime_u32(),
        relative_source_fund_heights in vec(0.0..1.0, 1..=MAX_TRANSPARENT_INPUTS),
        transaction_version in 4_u8..=5,
    ) {
        let _init_guard = zebra_test::init();

        let (unlock_time, block_time) = if first_datetime < second_datetime {
            (first_datetime, second_datetime)
        } else if first_datetime > second_datetime {
            (second_datetime, first_datetime)
        } else if first_datetime == DateTime::<Utc>::MAX_UTC {
            (first_datetime - Duration::nanoseconds(1), first_datetime)
        } else {
            (first_datetime, first_datetime + Duration::nanoseconds(1))
        };

        // Lock time timestamps < 500_000_000 seconds are stored as u32 values that
        // are reinterpreted as block heights on round-trip. Skip those cases.
        prop_assume!(unlock_time.timestamp() >= 500_000_000);

        let (transaction, known_utxos) = mock_transparent_transaction(
            &network,
            block_height,
            relative_source_fund_heights,
            transaction_version,
            LockTime::Time(unlock_time),
        );

        let transaction_id = transaction.unmined_id();

        let result = validate(transaction, block_height, block_time, known_utxos, network);

        prop_assert!(
            result.is_ok(),
            "Unexpected validation error: {}",
            result.unwrap_err()
        );
        prop_assert_eq!(result.unwrap().tx_id, transaction_id);
    }

    /// Test that a transaction the mempool verifier accepts, for a height in the same verification
    /// rules epoch as a later or equal block height, is accepted by the block transaction verifier
    /// at that height, with the same unmined ID, miner fee and signature operation count, whenever
    /// it passes the block context rules there. The block verifier reuses the mempool's
    /// verification of a transaction like this in a block on the mempool's tip, and takes its fee
    /// and signature operations from the mempool, so a transaction that breaks this would let the
    /// block verifier accept blocks that nodes which verify the transaction in full reject.
    ///
    /// The transactions are transparent transfers with standard P2SH inputs, some with signature
    /// operations in their redeem scripts or outputs, against a mock state that has every spent
    /// output and accepts every nullifier and anchor. `block::tests::mempool_reuse` covers mempool
    /// verifications for later heights than the block's, and a shielded transaction with real
    /// proofs.
    ///
    /// [`BlockTxVerifier`](transaction::BlockTxVerifier) and
    /// [`MempoolTxVerifier`](transaction::MempoolTxVerifier) are separate services, so
    /// nothing in the type system enforces this. See
    /// <https://github.com/ZcashFoundation/zebra/issues/9301>.
    ///
    /// The block time is the next median-time-past plus one second, mirroring the `min_time`
    /// that `getblocktemplate` gives miners, which is the earliest time a block containing a
    /// mempool transaction can have.
    #[test]
    fn mempool_acceptance_implies_block_acceptance(
        (network, block_height, mempool_height) in same_epoch_heights_strategy(),
        next_median_time_past in datetime_u32(),
        relative_source_fund_heights in vec(0.0..1.0, 1..=MAX_TRANSPARENT_INPUTS),
        transaction_version in 4_u8..=5,
        lock_time in lock_time_strategy(),
        sigops in mock_sigops_strategy(),
    ) {
        let _init_guard = zebra_test::init();

        // The mempool rejects transactions whose lock time has not passed as of the next
        // median-time-past, so a block containing them can only be mined at a later time.
        prop_assume!(next_median_time_past < DateTime::<Utc>::MAX_UTC);
        let block_time = next_median_time_past + Duration::seconds(1);

        // It expires at the block's height, so it hasn't expired at the mempool's height either.
        let (transaction, known_utxos) = mock_funded_transparent_transaction(
            &network,
            block_height,
            relative_source_fund_heights,
            transaction_version,
            lock_time,
        );
        let (transaction, known_utxos) = sigops.apply(transaction, known_utxos);

        let mempool_result = validate_mempool(
            transaction.clone(),
            mempool_height,
            next_median_time_past,
            known_utxos.clone(),
            network.clone(),
        );

        // Transactions the mempool rejects say nothing about block verification: the mempool
        // applies policy rules (ZIP-317, input standardness) that blocks do not. These cases are
        // rejected, so a change that makes the mempool reject most transactions fails the test.
        let Ok(mempool_response) = mempool_result else {
            return Err(TestCaseError::reject("the mempool rejects the transaction"));
        };
        // The block verifier only reuses the mempool's verification of a transaction that passes
        // the block context rules at the block.
        let block = transaction::BlockContext {
            height: block_height,
            time: block_time,
            network_upgrade: NetworkUpgrade::current(&network, block_height),
        };
        prop_assume!(
            transaction::check_block_context_rules(&transaction, &block, &network, &ShieldedPoolFreezes::builtin(&network)).is_ok(),
            "the block context rules reject the transaction at the block"
        );
        let verified = mempool_response.transaction;

        let block_result = validate_with_state(
            transaction,
            block_height,
            block_time,
            next_median_time_past,
            known_utxos,
            network,
        );
        let block_response = block_result.map_err(|error| {
            TestCaseError::fail(format!(
                "the mempool accepted a transaction that block verification rejected, \
                 so the block verifier would accept it from the mempool: {error}"
            ))
        })?;

        prop_assert_eq!(block_response.tx_id, verified.transaction.id);
        prop_assert_eq!(block_response.miner_fee, Some(verified.miner_fee));
        prop_assert_eq!(block_response.sigops, verified.block_sigop_count());
    }

    /// Test that the block transaction verifier gives the same result for a transaction at the
    /// first and last heights of a verification rules epoch, if the transaction passes the block
    /// context rules at both.
    ///
    /// # Correctness
    ///
    /// The block verifier reuses the mempool's verification of a transaction in a block at any
    /// height in the epoch that the mempool verified it in, and only checks
    /// `check_block_context_rules` again at the block's height. So the rest of the transaction
    /// verifier must give the same result at every height in an epoch. A rule that activates
    /// inside an epoch activates after its first height and by its last height, so this fails if
    /// such a rule is added outside `check_block_context_rules`, for the transactions this
    /// generates. Such a rule belongs in `check_block_context_rules`, or its activation height
    /// must start an epoch in `VerificationRulesEpoch`.
    ///
    /// The transactions are transparent transfers, so this can't see a rule that only changes how
    /// shielded proofs or signatures are verified.
    #[test]
    fn block_verification_only_depends_on_the_height_through_the_block_context_rules(
        (network, first, last) in epoch_heights_strategy(),
        block_time in datetime_u32(),
        relative_source_fund_heights in vec(0.0..1.0, 1..=MAX_TRANSPARENT_INPUTS),
        transaction_version in 4_u8..=5,
        sigops in mock_sigops_strategy(),
    ) {
        let _init_guard = zebra_test::init();

        // It expires at the epoch's last height, so it hasn't expired at either height.
        let (transaction, known_utxos) = mock_funded_transparent_transaction(
            &network,
            last,
            relative_source_fund_heights,
            transaction_version,
            LockTime::unlocked(),
        );
        let (transaction, known_utxos) = sigops.apply(transaction, known_utxos);

        let network_upgrade = NetworkUpgrade::current(&network, first);
        for height in [first, last] {
            let block = transaction::BlockContext {
                height,
                time: block_time,
                network_upgrade,
            };
            prop_assert!(
                transaction::check_block_context_rules(&transaction, &block, &network, &ShieldedPoolFreezes::builtin(&network)).is_ok(),
                "the transaction passes the block context rules at {height:?}",
            );
        }

        let verify_at = |height| {
            validate_with_state(
                transaction.clone(),
                height,
                block_time,
                block_time,
                known_utxos.clone(),
                network.clone(),
            )
            .map(|response| (response.tx_id, response.miner_fee, response.sigops))
            .map_err(|error| error.to_string())
        };
        prop_assert_eq!(verify_at(first), verify_at(last));
    }
}

/// Generates a [`LockTime`], weighted so that a substantial share of the generated
/// transactions are unlocked and therefore reach the later verification checks.
///
/// An unweighted `any::<LockTime>()` almost always produces a lock time in the far future,
/// which the mempool rejects, leaving
/// [`mempool_acceptance_implies_block_acceptance`] with nothing to compare.
fn lock_time_strategy() -> impl Strategy<Value = LockTime> {
    prop_oneof![
        2 => Just(LockTime::Height(block::Height(0))),
        1 => any::<LockTime>(),
    ]
}

/// Generates an arbitrary [`block::Height`] after the Sapling activation height
/// on an arbitrary network.
///
/// A proptest [`Strategy`] that generates random tuples with:
///
/// - a network (mainnet or testnet);
/// - a block height between the Sapling activation height (inclusive) on that
///   network and the maximum transaction expiry height.
fn sapling_onwards_strategy() -> impl Strategy<Value = (Network, block::Height)> {
    any::<Network>().prop_flat_map(|network| {
        let start_height_value = NetworkUpgrade::Sapling
            .activation_height(&network)
            .expect("Sapling to have an activation height")
            .0;

        let end_height_value = block::Height::MAX_EXPIRY_HEIGHT.0;

        (start_height_value..=end_height_value)
            .prop_map(move |height_value| (network.clone(), block::Height(height_value)))
    })
}

/// Generates a network, a block height from the Sapling activation height onward, and a height at
/// or below it in the same verification rules epoch, which the mempool verified the block's
/// transaction for.
///
/// A quarter of the cases use the block's height. That is the usual case: the mempool verifies its
/// transactions for the height after its tip, which is the height of a block on that tip.
fn same_epoch_heights_strategy() -> impl Strategy<Value = (Network, block::Height, block::Height)> {
    sapling_onwards_strategy().prop_flat_map(|(network, block_height)| {
        let start = transaction::VerificationRulesEpoch::containing(
            &network,
            &ShieldedPoolFreezes::builtin(&network),
            block_height,
        )
        .start();
        prop_oneof![
            1 => Just(block_height.0),
            3 => start.0..=block_height.0,
        ]
        .prop_map(move |mempool_height| {
            (network.clone(), block_height, block::Height(mempool_height))
        })
    })
}

/// Generates a network, and the first and last heights of one of its verification rules epochs
/// from the Sapling activation height onward. The last epoch has no last height, so this uses a
/// height far after its first height.
fn epoch_heights_strategy() -> impl Strategy<Value = (Network, block::Height, block::Height)> {
    any::<Network>()
        .prop_flat_map(|network| {
            let mut start = NetworkUpgrade::Sapling
                .activation_height(&network)
                .expect("Sapling has an activation height");
            let mut starts = vec![start];
            while let Some(last) = transaction::VerificationRulesEpoch::containing(
                &network,
                &ShieldedPoolFreezes::builtin(&network),
                start,
            )
            .last()
            {
                start = last
                    .next()
                    .expect("epochs end far below the maximum height");
                starts.push(start);
            }
            (Just(network), proptest::sample::select(starts))
        })
        .prop_map(|(network, start)| {
            let epoch = transaction::VerificationRulesEpoch::containing(
                &network,
                &ShieldedPoolFreezes::builtin(&network),
                start,
            );
            let last = epoch.last().unwrap_or_else(|| {
                block::Height(
                    epoch
                        .start()
                        .0
                        .saturating_add(1_000_000)
                        .min(block::Height::MAX_EXPIRY_HEIGHT.0),
                )
            });
            (network, epoch.start(), last)
        })
}

/// Signature operations added to a mock transaction's transparent transfers.
#[derive(Clone, Copy, Debug)]
struct MockSigops {
    /// The number of `OP_CHECKSIG`s after `OP_FALSE` in each output script.
    output: u8,
    /// Whether each input's redeem script is `OP_0 OP_IF OP_CHECKSIG OP_ENDIF OP_1`, which has one
    /// signature operation that never runs, instead of `OP_TRUE`.
    redeem: bool,
}

/// Generates the signature operations to add to a mock transaction.
fn mock_sigops_strategy() -> impl Strategy<Value = MockSigops> {
    (0_u8..=3, any::<bool>()).prop_map(|(output, redeem)| MockSigops { output, redeem })
}

impl MockSigops {
    /// Returns `transaction`, a mock transaction with transparent transfers, and its spent
    /// outputs `known_utxos`, with these signature operations.
    ///
    /// The output scripts of the mock transfers are `OP_FALSE`, and their inputs push the redeem
    /// script `OP_TRUE` of the P2SH outputs they spend.
    fn apply(
        self,
        transaction: Transaction,
        mut known_utxos: HashMap<transparent::OutPoint, transparent::OrderedUtxo>,
    ) -> (
        Transaction,
        HashMap<transparent::OutPoint, transparent::OrderedUtxo>,
    ) {
        let mut output_script = vec![0x00];
        output_script.resize(1 + usize::from(self.output), 0xac);
        let output_script = transparent::Script::new(&output_script);
        let outputs = transaction
            .outputs()
            .into_iter()
            .map(|mut output| {
                output.lock_script = output_script.clone();
                output
            })
            .collect();
        let mut transaction = transaction.with_transparent_outputs(outputs);

        if self.redeem {
            // An unlock script that pushes the redeem script, and the P2SH output script with the
            // redeem script's hash.
            let unlock_script = transparent::Script::new(&[0x05, 0x00, 0x63, 0xac, 0x68, 0x51]);
            let mut lock_script = vec![0xa9, 0x14];
            lock_script.extend(
                hex::decode("2c93496b19af9ee138c38a1ac362a8de4a91e356")
                    .expect("the redeem script hash is valid hex"),
            );
            lock_script.push(0x87);
            let lock_script = transparent::Script::new(&lock_script);

            let inputs = transaction
                .inputs()
                .into_iter()
                .map(|mut input| {
                    if let transparent::Input::PrevOut {
                        unlock_script: script,
                        ..
                    } = &mut input
                    {
                        *script = unlock_script.clone();
                    }
                    input
                })
                .collect();
            transaction = transaction.with_transparent_inputs(inputs);
            for spent in known_utxos.values_mut() {
                spent.utxo.output.lock_script = lock_script.clone();
            }
        }

        (transaction, known_utxos)
    }
}

/// Create a mock transaction that only transfers transparent amounts.
///
/// # Parameters
///
/// - `network`: the network to use for the transaction (mainnet or testnet)
/// - `block_height`: the block height to be used for the transaction's expiry height as well as
///   the height that the transaction was (hypothetically) included in a block
/// - `relative_source_heights`: a list of values in the range `0.0..1.0`; each item results in the
///   creation of a transparent input and output, where the item itself represents a scaled value
///   to be converted into a block height between zero and `block_height` (see
///   [`scale_block_height`] for details) to serve as the block height that created the input UTXO
/// - `transaction_version`: a value that's either `4` or `5` indicating the transaction version to
///   be generated; [`sanitize_transaction_version`] selects V4 from Sapling until NU5, V5 from NU7
///   onward, and preserves either version between NU5 and NU7
/// - `lock_time`: the transaction lock time to be used (note that all transparent inputs have a
///   sequence number of `0`, so the lock time is enabled by default)
///
/// # Panics
///
/// - if the sanitized transaction version is not `4` or `5`
/// - if `relative_source_heights` has more than `u32::MAX` items (see
///   [`mock_transparent_transfers`] for details)
/// - if any item of `relative_source_heights` is not in the range `0.0..1.0` (see
///   [`scale_block_height`] for details)
fn mock_transparent_transaction(
    network: &Network,
    block_height: block::Height,
    relative_source_heights: Vec<f64>,
    transaction_version: u8,
    lock_time: LockTime,
) -> (
    Transaction,
    HashMap<transparent::OutPoint, transparent::OrderedUtxo>,
) {
    let (transaction_version, network_upgrade) =
        sanitize_transaction_version(network, transaction_version, block_height);

    // Create fake transparent transfers that should succeed
    let (inputs, outputs, known_utxos) =
        mock_transparent_transfers(relative_source_heights, block_height);

    // Create the mock transaction
    let expiry_height = block_height;

    let transaction = match transaction_version {
        4 => Transaction::test_v4(inputs, outputs, lock_time, expiry_height),
        5 => Transaction::test_v5(network_upgrade, inputs, outputs, lock_time, expiry_height),
        invalid_version => unreachable!("invalid transaction version: {}", invalid_version),
    };

    (transaction, known_utxos)
}

/// Sanitize a V4 or V5 transaction version so that it is supported at the specified `block_height`
/// of the `network`.
///
/// The version is reduced to V4 between Sapling and NU5 and raised to V5 from NU7 onward.
fn sanitize_transaction_version(
    network: &Network,
    transaction_version: u8,
    block_height: block::Height,
) -> (u8, NetworkUpgrade) {
    let network_upgrade = NetworkUpgrade::current(network, block_height);
    let min_version = if network_upgrade >= NetworkUpgrade::Nu7 {
        5
    } else {
        1
    };

    let max_version = {
        use NetworkUpgrade::*;

        match network_upgrade {
            Genesis => 1,
            BeforeOverwinter => 2,
            Overwinter => 3,
            Sapling | Blossom | Heartwood | Canopy => 4,
            Nu5 | Nu6 | Nu6_1 | Nu6_2 | Nu6_3 | Nu7 | Nu8 | Nu9 => 5,

            #[cfg(zcash_unstable = "zfuture")]
            NetworkUpgrade::ZFuture => u8::MAX,
        }
    };

    let sanitized_version = transaction_version.clamp(min_version, max_version);

    (sanitized_version, network_upgrade)
}

/// Create multiple mock transparent transfers.
///
/// Creates one mock transparent transfer per item in the `relative_source_heights` vector. Each
/// item represents a relative scale (in the range `0.0..1.0`) representing the scale to obtain a
/// block height between the genesis block and the specified `block_height`. Each block height is
/// then used as the height for the source of the UTXO that will be spent by the transfer.
///
/// The function returns a list of inputs and outputs to be included in a mock transaction, as well
/// as a [`HashMap`] of source UTXOs to be sent to the transaction verifier.
///
/// # Panics
///
/// This will panic if there are more than [`u32::MAX`] items in `relative_source_heights`. Ideally
/// the tests should use a number of items at most [`MAX_TRANSPARENT_INPUTS`].
fn mock_transparent_transfers(
    relative_source_heights: Vec<f64>,
    block_height: block::Height,
) -> (
    Vec<transparent::Input>,
    Vec<transparent::Output>,
    HashMap<transparent::OutPoint, transparent::OrderedUtxo>,
) {
    let transfer_count = relative_source_heights.len();
    let mut inputs = Vec::with_capacity(transfer_count);
    let mut outputs = Vec::with_capacity(transfer_count);
    let mut known_utxos = HashMap::with_capacity(transfer_count);

    for (index, relative_source_height) in relative_source_heights.into_iter().enumerate() {
        let fake_source_fund_height =
            scale_block_height(None, block_height, relative_source_height);

        let outpoint_index = index
            .try_into()
            .expect("too many mock transparent transfers requested");

        let (input, output, new_utxos) = mock_transparent_transfer(
            fake_source_fund_height,
            true,
            outpoint_index,
            Amount::try_from(1).expect("invalid value"),
        );

        inputs.push(input);
        outputs.push(output);
        known_utxos.extend(new_utxos);
    }

    (inputs, outputs, known_utxos)
}

/// Selects a [`block::Height`] between `min_height` and `max_height` using the `scale` factor.
///
/// The `scale` must be in the range `0.0..1.0`, where `0.0` results in the selection of
/// `min_height` and `1.0` would select the `max_height` if the range was inclusive. The range is
/// exclusive however, so `max_height` is never selected (unless it is equal to `min_height`).
///
/// # Panics
///
/// - if `scale` is not in the range `0.0..1.0`
/// - if `min_height` is greater than `max_height`
fn scale_block_height(
    min_height: impl Into<Option<block::Height>>,
    max_height: impl Into<Option<block::Height>>,
    scale: f64,
) -> block::Height {
    assert!(scale >= 0.0);
    assert!(scale < 1.0);

    let min_height = min_height.into().unwrap_or(block::Height(0));
    let max_height = max_height.into().unwrap_or(block::Height::MAX);

    assert!(min_height <= max_height);

    let min_height_value = f64::from(min_height.0);
    let max_height_value = f64::from(max_height.0);
    let height_range = max_height_value - min_height_value;

    let new_height_value = (height_range * scale + min_height_value).floor();

    block::Height(new_height_value as u32)
}

/// Create a mock transaction that only transfers transparent amounts, and pays a miner fee
/// large enough to satisfy the mempool's ZIP-317 policy checks.
///
/// This is [`mock_transparent_transaction`] with higher-value input UTXOs. The mempool
/// verifier applies `zip317::mempool_checks()`, which the 1-zatoshi inputs used by
/// [`mock_transparent_transaction`] cannot pay for, so transactions built by that function
/// are always rejected before reaching the checks this module compares.
///
/// See [`mock_transparent_transaction`] for the parameters and panics.
fn mock_funded_transparent_transaction(
    network: &Network,
    block_height: block::Height,
    relative_source_heights: Vec<f64>,
    transaction_version: u8,
    lock_time: LockTime,
) -> (
    Transaction,
    HashMap<transparent::OutPoint, transparent::OrderedUtxo>,
) {
    let (transaction_version, network_upgrade) =
        sanitize_transaction_version(network, transaction_version, block_height);

    let transfer_count = relative_source_heights.len();
    let mut inputs = Vec::with_capacity(transfer_count);
    let mut outputs = Vec::with_capacity(transfer_count);
    let mut known_utxos = HashMap::with_capacity(transfer_count);

    for (index, relative_source_height) in relative_source_heights.into_iter().enumerate() {
        let fake_source_fund_height =
            scale_block_height(None, block_height, relative_source_height);

        let outpoint_index = index
            .try_into()
            .expect("too many mock transparent transfers requested");

        let (input, output, new_utxos) = mock_transparent_transfer(
            fake_source_fund_height,
            true,
            outpoint_index,
            Amount::try_from(MEMPOOL_FUNDED_INPUT_VALUE).expect("invalid value"),
        );

        inputs.push(input);
        outputs.push(output);
        known_utxos.extend(new_utxos);
    }

    let expiry_height = block_height;

    let transaction = match transaction_version {
        4 => Transaction::test_v4(inputs, outputs, lock_time, expiry_height),
        5 => Transaction::test_v5(network_upgrade, inputs, outputs, lock_time, expiry_height),
        6 => Transaction::test_v6(network_upgrade, inputs, outputs, lock_time, expiry_height),
        invalid_version => unreachable!("invalid transaction version: {}", invalid_version),
    };

    (transaction, known_utxos)
}

/// Returns a mock state service that answers every request the block and mempool transaction
/// verifiers make, using `known_utxos` as the entire best chain UTXO set.
///
/// Nullifier and anchor checks always succeed: this module compares the two verifiers against
/// each other, and contextual validity is not what distinguishes them.
fn mock_state_service(
    known_utxos: HashMap<transparent::OutPoint, transparent::OrderedUtxo>,
    next_median_time_past: DateTime32,
) -> impl tower::Service<
    zs::Request,
    Response = zs::Response,
    Error = BoxError,
    Future = impl Send + 'static,
> + Send
       + Clone
       + 'static {
    let known_utxos = Arc::new(known_utxos);

    tower::service_fn(move |request: zs::Request| {
        let known_utxos = known_utxos.clone();

        async move {
            let response = match request {
                // The mempool verifier looks up spent outputs in the best chain.
                zs::Request::UnspentBestChainUtxo(outpoint) => zs::Response::UnspentBestChainUtxo(
                    known_utxos
                        .get(&outpoint)
                        .map(|ordered_utxo| ordered_utxo.utxo.clone()),
                ),
                // The block verifier only reaches the state for outputs that are not in the
                // request's `known_utxos`.
                zs::Request::AwaitUtxo(outpoint) => zs::Response::Utxo(
                    known_utxos
                        .get(&outpoint)
                        .expect("mock state contains every spent UTXO")
                        .utxo
                        .clone(),
                ),
                zs::Request::BestChainNextMedianTimePast => {
                    zs::Response::BestChainNextMedianTimePast(next_median_time_past)
                }
                zs::Request::CheckBestChainTipNullifiersAndAnchors(_) => {
                    zs::Response::ValidBestChainTipNullifiersAndAnchors
                }
                request => unreachable!("unexpected state request: {request:?}"),
            };

            Ok::<_, BoxError>(response)
        }
    })
}

/// Validate a `transaction` using a [`transaction::MempoolTxVerifier`] and return the result.
///
/// The verifier is given no mempool handle, so every spent output must be in `known_utxos`.
fn validate_mempool(
    transaction: Transaction,
    height: block::Height,
    next_median_time_past: DateTime<Utc>,
    known_utxos: HashMap<transparent::OutPoint, transparent::OrderedUtxo>,
    network: Network,
) -> Result<transaction::MempoolResponse, TransactionError> {
    zebra_test::MULTI_THREADED_RUNTIME.block_on(async {
        let next_median_time_past = DateTime32::try_from(next_median_time_past)
            .expect("test median-time-past is generated by `datetime_u32()`");
        let state_service = mock_state_service(known_utxos, next_median_time_past);

        let verifier = transaction::MempoolTxVerifier::new_for_tests(&network, state_service);
        let verifier = Buffer::new(verifier, 10);

        verifier
            .oneshot(transaction::MempoolRequest {
                transaction: UnminedTx::from(Arc::new(transaction)),
                height,
            })
            .await
            .map_err(|err| {
                *err.downcast()
                    .expect("error type should be TransactionError")
            })
    })
}

/// Validate a `transaction` using a [`transaction::BlockTxVerifier`] backed by a state
/// service, and return the result.
///
/// Unlike [`validate`], this passes empty `known_utxos` in the request so that the verifier
/// resolves every spent output through the same mock state as [`validate_mempool`]. This
/// keeps the two verification paths comparable.
fn validate_with_state(
    transaction: Transaction,
    height: block::Height,
    block_time: DateTime<Utc>,
    next_median_time_past: DateTime<Utc>,
    known_utxos: HashMap<transparent::OutPoint, transparent::OrderedUtxo>,
    network: Network,
) -> Result<transaction::BlockResponse, TransactionError> {
    zebra_test::MULTI_THREADED_RUNTIME.block_on(async {
        let next_median_time_past = DateTime32::try_from(next_median_time_past)
            .expect("test median-time-past is generated by `datetime_u32()`");
        let state_service = mock_state_service(known_utxos, next_median_time_past);

        let verifier = transaction::BlockTxVerifier::new(&network, state_service);
        let verifier = Buffer::new(verifier, 10);
        let transaction_hash = transaction.hash();

        verifier
            .oneshot(transaction::BlockRequest {
                transaction_hash,
                transaction: Arc::new(transaction),
                known_utxos: Arc::new(HashMap::new()),
                height,
                time: block_time,
            })
            .await
            .map_err(|err| {
                *err.downcast()
                    .expect("error type should be TransactionError")
            })
    })
}

/// Validate a `transaction` using a [`transaction::BlockTxVerifier`] and return the result.
///
/// Configures an asynchronous runtime to run the verifier, sets it up and then uses it verify a
/// `transaction` using the provided parameters.
fn validate(
    transaction: Transaction,
    height: block::Height,
    block_time: DateTime<Utc>,
    known_utxos: HashMap<transparent::OutPoint, transparent::OrderedUtxo>,
    network: Network,
) -> Result<transaction::BlockResponse, TransactionError> {
    zebra_test::MULTI_THREADED_RUNTIME.block_on(async {
        // Initialize the verifier
        let state_service =
            tower::service_fn(|_| async { unreachable!("State service should not be called") });
        let verifier = transaction::BlockTxVerifier::new(&network, state_service);
        let verifier = Buffer::new(verifier, 10);
        let transaction_hash = transaction.hash();

        // Test the transaction verifier
        verifier
            .clone()
            .oneshot(transaction::BlockRequest {
                transaction_hash,
                transaction: Arc::new(transaction),
                known_utxos: Arc::new(known_utxos),
                height,
                time: block_time,
            })
            .await
            .map_err(|err| {
                *err.downcast()
                    .expect("error type should be TransactionError")
            })
    })
}
