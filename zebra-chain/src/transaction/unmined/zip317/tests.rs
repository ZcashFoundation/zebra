//! ZIP-317 tests.

use std::{cmp::max, sync::Arc};

use proptest::{collection::vec, prelude::*};
use zcash_primitives::transaction::{
    self as zp_tx,
    fees::{transparent::InputSize, zip317::FeeRule, FeeRule as _},
};
use zcash_protocol::consensus::{BlockHeight, MainNetwork};

use super::{
    conventional_actions, conventional_fee, mempool_checks, unpaid_actions, Amount, Error,
    GRACE_ACTIONS, MARGINAL_FEE, P2PKH_STANDARD_OUTPUT_SIZE,
};
use crate::{
    block::{Height, MAX_BLOCK_BYTES},
    parameters::NetworkUpgrade,
    serialization::ZcashSerialize,
    transaction::{self, arbitrary::fake_bundle_for_branch, LockTime, Transaction, UnminedTx},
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

/// Returns `transaction` with an Ironwood bundle of `actions` fake actions added.
fn with_ironwood_actions(transaction: Transaction, actions: usize) -> Transaction {
    let data = transaction.0.into_data();
    let ironwood = fake_bundle_for_branch(
        data.consensus_branch_id(),
        ::orchard::ValuePool::Ironwood,
        actions,
        1,
    )
    .expect("V7 transactions have Ironwood bundles");
    let data = zp_tx::TransactionData::from_parts_with_value_pool_deltas(
        data.version(),
        data.consensus_branch_id(),
        data.lock_time(),
        data.expiry_height(),
        Default::default(),
        data.transparent_bundle().cloned(),
        None,
        None,
        None,
        Some(ironwood),
        None,
        Default::default(),
    )
    .expect("a transparent and Ironwood V7 transaction has no conflicting bundles");

    Transaction(data.freeze().expect("built from valid components"))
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

/// Returns a V7 transaction whose only transparent entries are one legacy transparent input for
/// each length in `legacy_script_lens` and one post-quantum (PQ) input for each length in
/// `pq_script_lens`, with input scripts of those lengths.
fn v7_transaction_with_inputs(
    legacy_script_lens: &[usize],
    pq_script_lens: &[usize],
) -> Transaction {
    let legacy_inputs = legacy_script_lens
        .iter()
        .map(|&script_len| transparent::Input::PrevOut {
            outpoint: transparent::OutPoint {
                hash: transaction::Hash([0x21; 32]),
                index: 0,
            },
            unlock_script: transparent::Script::new(&vec![0x51; script_len]),
            sequence: u32::MAX,
        })
        .collect();
    let pq_inputs = pq_script_lens
        .iter()
        .map(|&script_len| transparent::PqInput {
            outpoint: transparent::OutPoint {
                hash: transaction::Hash([0x41; 32]),
                index: 0,
            },
            sequence: u32::MAX,
            unlock_script: transparent::Script::new(&vec![0x51; script_len]),
        })
        .collect();

    Transaction::test_v7(
        legacy_inputs,
        Vec::new(),
        pq_inputs,
        Vec::new(),
        LockTime::unlocked(),
        Height(1),
    )
}

#[test]
fn zip317_counts_pq_inputs_and_outputs() {
    // Five 42-byte PQ outputs are 210 bytes, which is seven 34-byte standard outputs.
    assert_eq!(conventional_actions(&pq_only_transaction(0, 0, 5)), 7);

    // From Revision 3 (NU8) and ZIP 273, PQ inputs count one logical action per 800 encoded input
    // bytes. Each PQ input is 42 bytes, then its script with a CompactSize length prefix. Three
    // inputs with 1,555-byte scripts (`42 + 3 + 1,555 = 1,600` bytes each) are 4,800 bytes, which
    // the consolidation discount halves to 2,400 bytes, three 800-byte PQ input actions. One more
    // script byte each (4,803 bytes, 2,402 after the discount) needs a fourth action.
    assert_eq!(conventional_actions(&pq_only_transaction(3, 1_555, 0)), 3);
    assert_eq!(conventional_actions(&pq_only_transaction(3, 1_556, 0)), 4);

    // With as many PQ outputs as PQ inputs there is no discount. Two inputs with 1,555-byte
    // scripts are 3,200 bytes, four actions, and one more script byte each (3,202 bytes) needs a
    // fifth.
    assert_eq!(conventional_actions(&pq_only_transaction(2, 1_555, 2)), 4);
    assert_eq!(conventional_actions(&pq_only_transaction(2, 1_556, 2)), 5);

    // The credit is rounded down, so the retained bytes are rounded up: 295 + 4,506 = 4,801
    // bytes earn a 2,400-byte credit, and the 2,401 bytes left need four actions. Rounding the
    // credit up would leave 2,400 bytes, three actions.
    assert_eq!(
        conventional_actions(&v7_transaction_with_inputs(&[], &[252, 4_461])),
        4
    );
}

/// Shielding 20 single-key Bonsai rewards into Ironwood pays for half of the 158,060 PQ input
/// bytes, 99 input actions, plus its 2 Ironwood actions. The serialized size is unchanged, so
/// the size-based minimum fee still applies to the whole transaction.
#[test]
fn shielding_pq_rewards_pays_full_price_for_ironwood() {
    let tx = UnminedTx::from(Arc::new(with_ironwood_actions(
        pq_only_transaction(20, 7_858, 0),
        2,
    )));
    assert_eq!(conventional_actions(&tx.transaction), 101);
    assert!(tx.size > 158_000);

    for (fee, expected) in [(40_400, Ok(())), (40_399, Err(Error::UnpaidActions))] {
        let fee = Amount::try_from(fee).expect("the fee is far below MAX_MONEY");
        assert_eq!(
            mempool_checks(unpaid_actions(&tx, fee), fee, tx.size),
            expected,
            "fee = {fee:?}"
        );
    }
}

/// The consolidation discount credits each PQ input that removes a transparent output: every
/// legacy or PQ transparent output offsets one removal, and legacy inputs earn no credit.
#[test]
fn consolidation_counts_all_transparent_outputs_and_only_discounts_pq_inputs() {
    // Two single-key inputs are 15,806 bytes. No outputs halve them to 7,903 bytes, 10 actions,
    // one output keeps three quarters, 11,855 bytes or 15 actions, and two or more outputs keep
    // all of them, 20 actions.
    for (outputs, actions) in [(0, 10), (1, 15), (2, 20), (3, 20)] {
        assert_eq!(
            conventional_actions(&pq_only_transaction(2, 7_858, outputs)),
            actions,
            "outputs = {outputs}"
        );
    }

    // Three legacy inputs and a legacy output beside 20 single-key inputs and one PQ output: the
    // 480 legacy input bytes count in full, and two outputs leave 18 removals, so 55% of the
    // 158,060 PQ input bytes count, `ceiling((5 * 480 + 86,933) / 800) = 112` actions. Counting
    // the legacy inputs as removals too would give fewer.
    let pq_input = transparent::PqInput {
        outpoint: transparent::OutPoint {
            hash: transaction::Hash([1; 32]),
            index: 0,
        },
        sequence: u32::MAX,
        unlock_script: transparent::Script::new(&[0x51; 7_858]),
    };
    let legacy_input = transparent::Input::PrevOut {
        outpoint: transparent::OutPoint {
            hash: transaction::Hash([2; 32]),
            index: 0,
        },
        sequence: u32::MAX,
        unlock_script: transparent::Script::new(&[0x51; 117]),
    };
    let tx = Transaction::test_v7(
        vec![legacy_input; 3],
        vec![transparent::Output::new(
            Amount::try_from(1_000).unwrap(),
            transparent::Script::new(&[0x51; 25]),
        )],
        vec![pq_input; 20],
        vec![transparent::PqOutput::new(
            Amount::try_from(1_000).unwrap(),
            bonsai_lock(2),
        )],
        LockTime::unlocked(),
        Height(1),
    );
    assert_eq!(conventional_actions(&tx), 112);
}

/// The size of each PQ input is `36 + 4 + 2 + CompactSizeLen(L) + L` bytes, where `L` is the
/// length of its input script, across the length prefix boundaries at 253 and 65,536 bytes.
/// Under Revision 3 and [ZIP 273] (800 post-quantum input bytes per logical action from NU8),
/// a single-key Bonsai spend (7,858-byte script, 7,903 bytes) counts 10 logical actions and a
/// 2-of-3 Bonsai spend (15,761-byte script, 15,806 bytes) counts 20 logical actions.
///
/// [ZIP 273]: https://zips.z.cash/zip-0273#fees
#[test]
fn zip317_pq_input_and_output_size_vectors() {
    for (script_len, input_bytes, actions) in [
        (252, 295, 2),
        (253, 298, 2),
        (1_555, 1_600, 2),
        (1_556, 1_601, 3),
        (2_355, 2_400, 3),
        (2_356, 2_401, 4),
        (7_858, 7_903, 10),
        (7_955, 8_000, 10),
        (7_956, 8_001, 11),
        (15_761, 15_806, 20),
        (65_535, 65_580, 82),
        (65_536, 65_583, 82),
        (65_553, 65_600, 82),
        (65_554, 65_601, 83),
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

    // Verify the 1-byte -> 3-byte CompactSize jump at 252/253 across an action boundary above
    // GRACE_ACTIONS: pairing a 252-byte script (295 bytes) vs a 253-byte script (298 bytes) with
    // a 4,459-byte script (`42 + 3 + 4,459 = 4,504` bytes) moves total PQ input bytes from 4,799
    // to 4,802. The consolidation discount halves two inputs without outputs, rounding the kept
    // bytes up, so that is 2,400 (3 actions) or 2,401 (4 actions). Sizing either script with the
    // wrong prefix length gives 4,800 or 4,801 bytes and flips the result.
    assert_eq!(
        conventional_actions(&v7_transaction_with_inputs(&[], &[252, 4_459])),
        3
    );
    assert_eq!(
        conventional_actions(&v7_transaction_with_inputs(&[], &[253, 4_459])),
        4
    );

    let single_key = UnminedTx::from(Arc::new(pq_only_transaction(1, 7_858, 0)));
    assert_eq!(u64::from(single_key.conventional_fee), 10 * MARGINAL_FEE);
    assert_eq!(
        unpaid_actions(
            &single_key,
            Amount::try_from(10 * MARGINAL_FEE).expect("4,000 zatoshis is far below MAX_MONEY")
        ),
        0
    );
    assert_eq!(
        unpaid_actions(
            &single_key,
            Amount::try_from(10 * MARGINAL_FEE - 1).expect("3,999 zatoshis is far below MAX_MONEY")
        ),
        1
    );

    // Beside one single-key input of 10 actions, 8 PQ outputs are 336 bytes, which is 10
    // 34-byte output actions, and 9 PQ outputs are 378 bytes, which is 12 output actions.
    assert_eq!(conventional_actions(&pq_only_transaction(1, 7_858, 8)), 10);
    assert_eq!(conventional_actions(&pq_only_transaction(1, 7_858, 9)), 12);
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

/// From Revision 3 (NU8), the legacy input bytes `T` and the post-quantum (PQ) input bytes `P` of
/// a V7 transaction are combined before rounding, as `ceiling((5 * T + P) / 800)` ([ZIP 273]).
///
/// [ZIP 273]: https://zips.z.cash/zip-0273#fees
#[test]
fn zip317_v7_combines_legacy_and_800_byte_pq_inputs_before_rounding() {
    // A legacy input is `36 + 4 + 2 + 1 + L` bytes for a script of `L < 253` bytes, and a PQ input
    // is `36 + 4 + 2 + 3 + L` bytes for a script of `253 <= L < 65,536` bytes.
    for (legacy_script_len, pq_script_len, weighted_size, actions) in [
        // The ZIP 273 example: `T = 179` and `P = 1,505`.
        (136, 1_460, 2_400, 3),
        (136, 1_461, 2_401, 4),
        (137, 1_455, 2_400, 3),
        (137, 1_456, 2_401, 4),
    ] {
        assert_eq!(
            5 * (43 + legacy_script_len) + 45 + pq_script_len,
            weighted_size
        );
        assert_eq!(
            conventional_actions(&v7_transaction_with_inputs(
                &[legacy_script_len],
                &[pq_script_len]
            )),
            actions,
            "legacy_script_len = {legacy_script_len}, pq_script_len = {pq_script_len}"
        );
    }

    // A wallet that pays 1,000 zatoshis per logical action pays 10,000 zatoshis for a single-key
    // Bonsai spend, which covers its 10 actions.
    let single_key = UnminedTx::from(Arc::new(pq_only_transaction(1, 7_858, 0)));
    let wallet_fee = Amount::try_from(10_000).expect("10,000 zatoshis is far below MAX_MONEY");
    assert_eq!(
        mempool_checks(
            unpaid_actions(&single_key, wallet_fee),
            wallet_fee,
            single_key.size
        ),
        Ok(())
    );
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

    /// `conventional_actions` matches the [ZIP 248] / [ZIP 273] / [ZIP 317] Revision 3 formula,
    /// with the PQ consolidation discount, for V7 transactions with a mix of legacy and PQ inputs
    /// and outputs.
    ///
    /// [ZIP 248]: https://zips.z.cash/zip-0248
    /// [ZIP 273]: https://zips.z.cash/zip-0273
    /// [ZIP 317]: https://zips.z.cash/zip-0317
    #[test]
    fn prop_zip317_v7_conventional_actions_matches_revision_3(
        legacy_input_lens in vec(0usize..=300, 0..=4),
        legacy_output_lens in vec(0usize..=64, 0..=4),
        pq_input_lens in vec(0usize..=16_000, 0..=8),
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
        // inputs are 36 (outpoint) + 4 (sequence) + 2 (`TransparentSighashInfo`) + length-prefixed
        // script. Revision 3 weighs the legacy bytes `T` and the PQ bytes `P` as
        // `ceiling((5 * T + P) / 800)`.
        let legacy_in_total_size: usize = inputs
            .iter()
            .map(|input| input.zcash_serialized_size() + 2)
            .sum();
        let pq_in_total_size: usize = pq_inputs
            .iter()
            .map(|input| 36 + 4 + 2 + input.unlock_script.zcash_serialized_size())
            .sum();
        let tx_out_total_size: usize = outputs
            .iter()
            .map(ZcashSerialize::zcash_serialized_size)
            .sum::<usize>()
            + pq_outputs.len() * 42;

        // Independently round up the retained share of the PQ input bytes, instead of rounding
        // down the consolidation credit.
        let n = pq_inputs.len();
        let m = outputs.len() + pq_outputs.len();
        let pq_in_total_size = if n >= 2 && n > m {
            (pq_in_total_size * (n + m)).div_ceil(2 * n)
        } else {
            pq_in_total_size
        };

        let expected_logical_actions = max(
            (5 * legacy_in_total_size + pq_in_total_size).div_ceil(800),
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
            .map(|input| InputSize::Legacy(input.zcash_serialized_size()))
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
