//! ZIP-317 tests.

use std::{cmp::max, sync::Arc};

use proptest::{collection::vec, prelude::*};
use zcash_primitives::transaction::fees::{transparent::InputSize, zip317::FeeRule, FeeRule as _};
use zcash_protocol::consensus::{BlockHeight, MainNetwork};

use super::{
    conventional_actions, conventional_fee, mempool_checks, unpaid_actions, Amount, Error,
    GRACE_ACTIONS, MARGINAL_FEE, P2PKH_STANDARD_OUTPUT_SIZE,
};
use crate::{
    block::{Height, MAX_BLOCK_BYTES},
    parameters::NetworkUpgrade,
    serialization::ZcashSerialize,
    transaction::{self, LockTime, Transaction, UnminedTx},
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

/// Returns a V7 transaction whose only transparent entries are `inputs` legacy transparent inputs,
/// each with a `script_len`-byte input script, and the given `lock_time`.
fn v7_legacy_transaction(inputs: usize, script_len: usize, lock_time: LockTime) -> Transaction {
    let legacy_inputs = (0..inputs)
        .map(|i| transparent::Input::PrevOut {
            outpoint: transparent::OutPoint {
                hash: transaction::Hash([0x20 + i as u8; 32]),
                index: i as u32,
            },
            unlock_script: transparent::Script::new(&vec![0x51; script_len]),
            sequence: 0,
        })
        .collect();

    Transaction::test_v7(
        legacy_inputs,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        lock_time,
        Height(1),
    )
}

#[test]
fn zip317_counts_pq_inputs_and_outputs() {
    // Five 42-byte PQ outputs are 210 bytes, which is seven 34-byte standard outputs.
    assert_eq!(conventional_actions(&pq_only_transaction(0, 0, 5)), 7);

    // From Revision 3 (NU8), a standard input is 160 bytes. A PQ input is 42 bytes, then its
    // script with a length prefix. Three inputs with 117-byte scripts are 480 bytes, three
    // 160-byte standard inputs. One more script byte each needs a fourth action.
    assert_eq!(conventional_actions(&pq_only_transaction(3, 117, 0)), 3);
    assert_eq!(conventional_actions(&pq_only_transaction(3, 118, 0)), 4);
}

/// The size of each PQ input is `36 + 4 + 2 + CompactSizeLen(L) + L` bytes, where `L` is the
/// length of its input script, across the length prefix boundaries at 253 and 65,536 bytes.
/// Under Revision 3 (160-byte standard input size from NU8), [ZIP 273]'s single-key Bonsai spend
/// (7,858-byte script, 7,903 bytes) counts 50 logical actions and its 2-of-3 Bonsai spend
/// (15,761-byte script, 15,806 bytes) counts 99 logical actions.
///
/// [ZIP 273]: https://zips.z.cash/zip-0273
#[test]
fn zip317_pq_input_and_output_size_vectors() {
    for (script_len, input_bytes, actions) in [
        (252, 295, 2),
        (253, 298, 2),
        (275, 320, 2),
        (276, 321, 3),
        (7_858, 7_903, 50),
        (7_955, 8_000, 50),
        (7_956, 8_001, 51),
        (15_761, 15_806, 99),
        (65_535, 65_580, 410),
        (65_536, 65_583, 410),
        (65_553, 65_600, 410),
        (65_554, 65_601, 411),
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

    let single_key = UnminedTx::from(Arc::new(pq_only_transaction(1, 7_858, 0)));
    assert_eq!(u64::from(single_key.conventional_fee), 50 * MARGINAL_FEE);
    assert_eq!(
        unpaid_actions(
            &single_key,
            Amount::try_from(50 * MARGINAL_FEE).expect("valid fee")
        ),
        0
    );
    assert_eq!(
        unpaid_actions(
            &single_key,
            Amount::try_from(50 * MARGINAL_FEE - 1).expect("valid fee")
        ),
        1
    );

    // Beside one single-key input of 50 actions, 40 PQ outputs are 1,680 bytes, which is 50
    // actions, and 41 PQ outputs are 1,722 bytes, which is 51 actions.
    assert_eq!(conventional_actions(&pq_only_transaction(1, 7_858, 40)), 50);
    assert_eq!(conventional_actions(&pq_only_transaction(1, 7_858, 41)), 51);
}

/// For a V7 transaction ([ZIP 248]), each legacy transparent input contributes its 40-byte
/// `TransparentInputEffecting` plus its `TransparentInputAuth` (including the 2-byte
/// `TransparentSighashInfo`), divided by Revision 3's 160-byte `p2pkh_standard_input_size`.
///
/// [ZIP 248]: https://zips.z.cash/zip-0248
#[test]
fn zip317_v7_legacy_inputs_count_sighash_info_with_revision_3_input_size() {
    // A maximal 72-byte DER signature P2PKH scriptSig is 108 bytes (`1 + 72 + 1 + 1 + 33`),
    // giving `40 + 2 + 1 + 108 = 151` bytes per V7 legacy input (1 logical action under 160).
    let max_p2pkh = v7_legacy_transaction(3, 108, LockTime::unlocked());
    assert_eq!(conventional_actions(&max_p2pkh), 3);

    // With the 2-byte `TransparentSighashInfo`, a 117-byte scriptSig is `40 + 2 + 1 + 117 = 160`
    // bytes, and a 118-byte scriptSig is 161 bytes.
    assert_eq!(
        conventional_actions(&v7_legacy_transaction(2, 117, LockTime::unlocked())),
        2
    );
    assert_eq!(
        conventional_actions(&v7_legacy_transaction(2, 118, LockTime::unlocked())),
        3
    );

    let three_160_byte_inputs = UnminedTx::from(Arc::new(v7_legacy_transaction(
        3,
        117,
        LockTime::unlocked(),
    )));
    assert_eq!(conventional_actions(&three_160_byte_inputs.transaction), 3);
    assert_eq!(
        u64::from(conventional_fee(&three_160_byte_inputs.transaction)),
        3 * MARGINAL_FEE
    );
    assert_eq!(
        mempool_checks(
            unpaid_actions(
                &three_160_byte_inputs,
                Amount::try_from(3 * MARGINAL_FEE).expect("valid fee"),
            ),
            Amount::try_from(3 * MARGINAL_FEE).expect("valid fee"),
            three_160_byte_inputs.size,
        ),
        Ok(())
    );
    assert_eq!(
        conventional_actions(&v7_legacy_transaction(3, 118, LockTime::unlocked())),
        4
    );

    // The transparent bundle's `lock_time` and count fields are excluded, and a V7 transaction
    // without a transparent bundle has zero transparent input and output sizes.
    assert_eq!(
        conventional_actions(&v7_legacy_transaction(
            3,
            117,
            LockTime::Height(Height(499_999_999)),
        )),
        3
    );
    let no_transparent_bundle = v7_legacy_transaction(0, 0, LockTime::unlocked());
    assert!(no_transparent_bundle.transparent_bundle().is_none());
    assert_eq!(conventional_actions(&no_transparent_bundle), GRACE_ACTIONS);
}

/// Revision 3 raises `p2pkh_standard_input_size` from 150 to 160 bytes from NU8 activation for
/// transactions of every version, while keeping pre-V7 input sizes without `TransparentSighashInfo`
/// and keeping 150 bytes before NU8.
#[test]
fn zip317_revision_3_applies_to_all_versions_from_nu8() {
    let inputs_with_script_len = |count: usize, script_len: usize| -> Vec<transparent::Input> {
        (0..count)
            .map(|i| transparent::Input::PrevOut {
                outpoint: transparent::OutPoint {
                    hash: transaction::Hash([0x30 + i as u8; 32]),
                    index: i as u32,
                },
                unlock_script: transparent::Script::new(&vec![0x51; script_len]),
                sequence: u32::MAX,
            })
            .collect()
    };

    // Pre-V7 inputs have no `TransparentSighashInfo`, so a 119-byte scriptSig is
    // `40 + 1 + 119 = 160` bytes (480 bytes across 3 inputs: 4 actions at 150, 3 actions at 160),
    // and a 120-byte scriptSig is 161 bytes (483 bytes across 3 inputs: 4 actions at 160).
    for (script_len, pre_nu8_actions, nu8_actions) in [(119, 4, 3), (120, 4, 4)] {
        let inputs = inputs_with_script_len(3, script_len);

        let v5_nu7 = Transaction::test_v5_with_orchard(
            NetworkUpgrade::Nu7,
            inputs.clone(),
            Vec::new(),
            LockTime::unlocked(),
            Height(1),
            None,
        );
        let v5_nu8 = Transaction::test_v5_with_orchard(
            NetworkUpgrade::Nu8,
            inputs.clone(),
            Vec::new(),
            LockTime::unlocked(),
            Height(1),
            None,
        );
        let v6_nu7 = Transaction::test_v6_with_bundles(
            NetworkUpgrade::Nu7,
            inputs.clone(),
            Vec::new(),
            LockTime::unlocked(),
            Height(1),
            None,
            None,
        );
        let v6_nu8 = Transaction::test_v6_with_bundles(
            NetworkUpgrade::Nu8,
            inputs,
            Vec::new(),
            LockTime::unlocked(),
            Height(1),
            None,
            None,
        );

        assert_eq!(
            conventional_actions(&v5_nu7),
            pre_nu8_actions,
            "v5 Nu7 {script_len}"
        );
        assert_eq!(
            conventional_actions(&v6_nu7),
            pre_nu8_actions,
            "v6 Nu7 {script_len}"
        );
        assert_eq!(
            conventional_actions(&v5_nu8),
            nu8_actions,
            "v5 Nu8 {script_len}"
        );
        assert_eq!(
            conventional_actions(&v6_nu8),
            nu8_actions,
            "v6 Nu8 {script_len}"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// `conventional_actions` matches the [ZIP 248] / [ZIP 273] / [ZIP 317] Revision 3 formula for
    /// V7 transactions with a mix of legacy and PQ inputs and outputs.
    ///
    /// [ZIP 248]: https://zips.z.cash/zip-0248
    /// [ZIP 273]: https://zips.z.cash/zip-0273
    /// [ZIP 317]: https://zips.z.cash/zip-0317
    #[test]
    fn prop_zip317_v7_conventional_actions_matches_revision_3(
        legacy_input_lens in vec(0usize..=300, 0..=4),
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

        // Both V7 legacy inputs (`TransparentInputEffecting` + `TransparentInputAuth`) and PQ
        // inputs count 36 (outpoint) + 4 (sequence) + 2 (`TransparentSighashInfo`) + length-prefixed
        // script, divided by Revision 3's 160-byte standard P2PKH input size.
        let tx_in_total_size: usize = inputs
            .iter()
            .map(|input| input.zcash_serialized_size() + 2)
            .chain(
                pq_inputs
                    .iter()
                    .map(|input| 36 + 4 + 2 + input.unlock_script.zcash_serialized_size()),
            )
            .sum();
        let tx_out_total_size: usize = outputs
            .iter()
            .map(ZcashSerialize::zcash_serialized_size)
            .sum::<usize>()
            + pq_outputs.len() * 42;

        let expected_logical_actions = max(
            tx_in_total_size.div_ceil(160),
            tx_out_total_size.div_ceil(P2PKH_STANDARD_OUTPUT_SIZE),
        );
        let expected_actions = max(
            GRACE_ACTIONS,
            u32::try_from(expected_logical_actions).unwrap(),
        );

        let transaction = Transaction::test_v7(
            inputs,
            outputs,
            pq_inputs,
            pq_outputs,
            LockTime::unlocked(),
            Height(1),
        );

        prop_assert_eq!(conventional_actions(&transaction), expected_actions);
    }

    /// Before NU8, `conventional_actions` matches the `zcash_primitives` ZIP 317 fee rule (150-byte
    /// standard input size); at NU8, V5 and V6 transactions use Revision 3's 160-byte standard
    /// input size without V7's 2-byte `TransparentSighashInfo`.
    #[test]
    fn prop_zip317_pre_nu8_and_nu8_legacy_versions_match_fee_rules(
        legacy_input_lens in vec(0usize..=300, 0..=4),
        legacy_output_lens in vec(0usize..=64, 0..=4),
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

        let input_sizes: Vec<InputSize> = inputs
            .iter()
            .map(|input| InputSize::Known(input.zcash_serialized_size()))
            .collect();
        let output_sizes: Vec<usize> = outputs
            .iter()
            .map(ZcashSerialize::zcash_serialized_size)
            .collect();

        let fee_rule = FeeRule::standard();
        let height = BlockHeight::from_u32(1);
        let fee = fee_rule
            .fee_required(
                &MainNetwork,
                height,
                input_sizes,
                output_sizes.clone(),
                0,
                0,
                0,
                0,
            )
            .expect("the fee of a small transaction is valid");
        let pre_nu8_actions =
            u32::try_from(u64::from(fee) / u64::from(fee_rule.marginal_fee(&MainNetwork, height)))
                .unwrap();

        let tx_in_total_size: usize = inputs
            .iter()
            .map(ZcashSerialize::zcash_serialized_size)
            .sum();
        let tx_out_total_size: usize = output_sizes.into_iter().sum();
        let nu8_actions = max(
            GRACE_ACTIONS,
            u32::try_from(max(
                tx_in_total_size.div_ceil(160),
                tx_out_total_size.div_ceil(P2PKH_STANDARD_OUTPUT_SIZE),
            ))
            .unwrap(),
        );

        let v5_nu7 = Transaction::test_v5_with_orchard(
            NetworkUpgrade::Nu7,
            inputs.clone(),
            outputs.clone(),
            LockTime::unlocked(),
            Height(1),
            None,
        );
        let v6_nu7 = Transaction::test_v6_with_bundles(
            NetworkUpgrade::Nu7,
            inputs.clone(),
            outputs.clone(),
            LockTime::unlocked(),
            Height(1),
            None,
            None,
        );
        let v5_nu8 = Transaction::test_v5_with_orchard(
            NetworkUpgrade::Nu8,
            inputs.clone(),
            outputs.clone(),
            LockTime::unlocked(),
            Height(1),
            None,
        );
        let v6_nu8 = Transaction::test_v6_with_bundles(
            NetworkUpgrade::Nu8,
            inputs,
            outputs,
            LockTime::unlocked(),
            Height(1),
            None,
            None,
        );

        prop_assert_eq!(conventional_actions(&v5_nu7), pre_nu8_actions);
        prop_assert_eq!(conventional_actions(&v6_nu7), pre_nu8_actions);
        prop_assert_eq!(conventional_actions(&v5_nu8), nu8_actions);
        prop_assert_eq!(conventional_actions(&v6_nu8), nu8_actions);
    }
}
