//! ZIP-317 tests.

use proptest::{collection::vec, prelude::*};
use zcash_primitives::transaction::fees::{transparent::InputSize, zip317::FeeRule, FeeRule as _};
use zcash_protocol::consensus::{BlockHeight, MainNetwork};

use super::{conventional_actions, mempool_checks, Amount, Error, GRACE_ACTIONS, MARGINAL_FEE};
use crate::{
    block::{Height, MAX_BLOCK_BYTES},
    serialization::ZcashSerialize,
    transaction::{self, LockTime, Transaction},
    transparent::{self, PqFormat, PqScheme},
};

#[test]
fn zip317_unpaid_actions_err() {
    let check = mempool_checks(1, Amount::try_from(1).unwrap(), 1);

    assert!(check.is_err());
    assert_eq!(check.err(), Some(Error::UnpaidActions));
}

#[test]
fn zip317_minimum_rate_fee_err() {
    let check = mempool_checks(0, Amount::try_from(1).unwrap(), 1000);

    assert!(check.is_err());
    assert_eq!(check.err(), Some(Error::FeeBelowMinimumRate));
}

#[test]
fn zip317_mempool_checks_ok() {
    assert!(mempool_checks(0, Amount::try_from(100).unwrap(), 1000).is_ok())
}

#[test]
fn minimum_conventional_fee_passes_the_size_floor_at_any_size() {
    let min_conventional_fee = Amount::try_from(u64::from(GRACE_ACTIONS) * MARGINAL_FEE)
        .expect("the minimum conventional fee is far below the maximum amount");
    let max_block_size = usize::try_from(MAX_BLOCK_BYTES)
        .expect("the block size limit is 2 MB, which fits in usize");

    for transaction_size in [1, 1_000, 8_000, 8_010, 10_000, 100_000, max_block_size] {
        assert_eq!(
            mempool_checks(0, min_conventional_fee, transaction_size),
            Ok(()),
            "a transaction of {transaction_size} bytes that pays the minimum conventional fee \
             must pass the size-based minimum fee",
        );
    }
}

/// Returns a V7 transaction whose only transparent entries are `inputs` post-quantum (PQ)
/// inputs, each with a `script_len`-byte input script, and `outputs` PQ outputs.
fn pq_only_transaction(inputs: usize, script_len: usize, outputs: usize) -> Transaction {
    let input = transparent::PqInput {
        outpoint: transparent::OutPoint {
            hash: transaction::Hash([1; 32]),
            index: 0,
        },
        sequence: u32::MAX,
        unlock_script: transparent::Script::new(&vec![0x51; script_len]),
    };
    let output = transparent::PqOutput::new(Amount::try_from(1_000).unwrap(), bonsai_lock(2));

    Transaction::test_v7(
        Vec::new(),
        Vec::new(),
        vec![input; inputs],
        vec![output; outputs],
        LockTime::unlocked(),
        Height(1),
    )
}

/// Returns a Bonsai lock with every commitment byte set to `byte`.
fn bonsai_lock(byte: u8) -> transparent::PqLock {
    transparent::PqLock {
        format: PqFormat::ZERO,
        scheme: PqScheme::BONSAI,
        commitment: [byte; 32],
    }
}

#[test]
fn zip317_counts_pq_inputs_and_outputs() {
    // Five 42-byte PQ outputs are 210 bytes, which is seven 34-byte standard outputs.
    assert_eq!(conventional_actions(&pq_only_transaction(0, 0, 5)), 7);

    // A PQ input is 42 bytes, then its script with a length prefix. Three inputs with 107-byte
    // scripts are 450 bytes, three 150-byte standard inputs. One more script byte each needs a
    // fourth action.
    assert_eq!(conventional_actions(&pq_only_transaction(3, 107, 0)), 3);
    assert_eq!(conventional_actions(&pq_only_transaction(3, 108, 0)), 4);
}

/// The size of each PQ input is `36 + 4 + 2 + CompactSizeLen(L) + L` bytes, where `L` is the
/// length of its input script, across the length prefix boundaries at 253 and 65,536 bytes. A
/// single-key Bonsai spend has a 7,858-byte script ([ZIP 273]'s worked example), which counts 53
/// actions.
///
/// [ZIP 273]: https://zips.z.cash/zip-0273
#[test]
fn zip317_pq_input_and_output_size_vectors() {
    for (script_len, input_bytes, actions) in [
        (252, 295, 2),
        (253, 298, 2),
        (7_858, 7_903, 53),
        (7_905, 7_950, 53),
        (7_906, 7_951, 54),
        (65_535, 65_580, 438),
        (65_536, 65_583, 438),
    ] {
        let compact_size_len = match script_len {
            0..253 => 1,
            253..=0xffff => 3,
            _ => 5,
        };
        assert_eq!(42 + compact_size_len + script_len, input_bytes);
        assert_eq!(
            conventional_actions(&pq_only_transaction(1, script_len, 0)),
            actions,
            "script_len = {script_len}"
        );
    }

    // Beside one single-key input of 53 actions, 42 PQ outputs are 1,764 bytes, which is 52
    // actions, and 43 PQ outputs are 1,806 bytes, which is 54 actions.
    assert_eq!(conventional_actions(&pq_only_transaction(1, 7_858, 42)), 53);
    assert_eq!(conventional_actions(&pq_only_transaction(1, 7_858, 43)), 54);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// `conventional_actions` matches the action count of the `zcash_primitives` ZIP 317 fee
    /// rule for a mix of legacy and PQ inputs and outputs, given the ZIP's sizes of PQ inputs
    /// and outputs.
    #[test]
    fn prop_zip317_conventional_actions_matches_common_fee_rule(
        legacy_input_lens in vec(0usize..=200, 0..=4),
        legacy_output_lens in vec(0usize..=64, 0..=4),
        pq_input_lens in vec(0usize..=8_000, 0..=4),
        pq_output_count in 0usize..=10,
    ) {
        let inputs: Vec<transparent::Input> = legacy_input_lens
            .iter()
            .enumerate()
            .map(|(i, &len)| transparent::Input::PrevOut {
                outpoint: transparent::OutPoint {
                    hash: transaction::Hash([0x10 + i as u8; 32]),
                    index: i as u32,
                },
                unlock_script: transparent::Script::new(&vec![0x51; len]),
                sequence: u32::MAX,
            })
            .collect();
        let outputs: Vec<transparent::Output> = legacy_output_lens
            .iter()
            .map(|&len| {
                transparent::Output::new(
                    Amount::try_from(1_000).unwrap(),
                    transparent::Script::new(&vec![0x51; len]),
                )
            })
            .collect();
        let pq_inputs: Vec<transparent::PqInput> = pq_input_lens
            .iter()
            .enumerate()
            .map(|(i, &len)| transparent::PqInput {
                outpoint: transparent::OutPoint {
                    hash: transaction::Hash([0x40 + i as u8; 32]),
                    index: i as u32,
                },
                sequence: u32::MAX,
                unlock_script: transparent::Script::new(&vec![0x51; len]),
            })
            .collect();
        let pq_outputs: Vec<transparent::PqOutput> = (0..pq_output_count)
            .map(|i| {
                transparent::PqOutput::new(Amount::try_from(1_000).unwrap(), bonsai_lock(i as u8))
            })
            .collect();

        // The ZIP's sizes: a PQ input is its outpoint, sequence number, `TransparentSighashInfo`
        // and length-prefixed script, and a PQ output is 42 bytes.
        let input_sizes: Vec<InputSize> = inputs
            .iter()
            .map(|input| InputSize::Known(input.zcash_serialized_size()))
            .chain(pq_inputs.iter().map(|input| {
                InputSize::Known(36 + 4 + 2 + input.unlock_script.zcash_serialized_size())
            }))
            .collect();
        let output_sizes: Vec<usize> = outputs
            .iter()
            .map(ZcashSerialize::zcash_serialized_size)
            .chain(pq_outputs.iter().map(|_| 42))
            .collect();

        let transaction = Transaction::test_v7(
            inputs,
            outputs,
            pq_inputs,
            pq_outputs,
            LockTime::unlocked(),
            Height(1),
        );

        let fee_rule = FeeRule::standard();
        let height = BlockHeight::from_u32(1);
        let fee = fee_rule
            .fee_required(
                &MainNetwork,
                height,
                input_sizes,
                output_sizes,
                0,
                0,
                0,
                0,
            )
            .expect("the fee of a small transaction is valid");
        let actions = u64::from(fee) / u64::from(fee_rule.marginal_fee(&MainNetwork, height));

        prop_assert_eq!(u64::from(conventional_actions(&transaction)), actions);
    }
}
