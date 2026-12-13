//! Post-quantum (PQ) transparent inputs and outputs in V7 transactions: how they are numbered in
//! the UTXO set, and how they count in the transaction's value balance and lock time.

use std::collections::HashMap;

use proptest::prelude::*;

use crate::{
    block::Height,
    parameters::Network,
    transaction::{LockTime, Transaction},
    transparent::{self, CoinbaseSpendRestriction, PqFormat, PqScheme, PQ_COMMITMENT_LEN},
};

/// Returns a Bonsai lock with every commitment byte set to `byte`.
fn bonsai(byte: u8) -> transparent::PqLock {
    transparent::PqLock {
        format: PqFormat::ZERO,
        scheme: PqScheme::BONSAI,
        commitment: [byte; PQ_COMMITMENT_LEN],
    }
}

/// Returns a PQ output of `value` zatoshis with a Bonsai lock.
fn pq_output(value: i64, byte: u8) -> transparent::PqOutput {
    transparent::PqOutput::new(value.try_into().expect("valid amount"), bonsai(byte))
}

/// Returns a legacy output of `value` zatoshis that pays to `OP_TRUE`.
fn output(value: i64) -> transparent::Output {
    transparent::Output::new(
        value.try_into().expect("valid amount"),
        transparent::Script::new(&[0x51]),
    )
}

/// Returns a legacy input that spends output `index` of the transaction with hash `byte`.
fn input(byte: u8, index: u32, sequence: u32) -> transparent::Input {
    transparent::Input::PrevOut {
        outpoint: transparent::OutPoint {
            hash: crate::transaction::Hash([byte; 32]),
            index,
        },
        unlock_script: transparent::Script::new(&[]),
        sequence,
    }
}

/// Returns a PQ input that spends output `index` of the transaction with hash `byte`.
fn pq_input(byte: u8, index: u32, sequence: u32) -> transparent::PqInput {
    transparent::PqInput {
        outpoint: transparent::OutPoint {
            hash: crate::transaction::Hash([byte; 32]),
            index,
        },
        sequence,
        unlock_script: transparent::Script::new(&[0x51]),
    }
}

/// A transaction with one legacy input and output, then one PQ input and output.
fn mixed_transaction() -> Transaction {
    Transaction::test_v7(
        vec![input(1, 0, u32::MAX)],
        vec![output(5000)],
        vec![pq_input(2, 3, u32::MAX)],
        vec![pq_output(4000, 9)],
        LockTime::unlocked(),
        Height(20),
    )
}

#[test]
fn pq_outputs_follow_the_legacy_outputs_in_the_utxo_set() {
    let _init_guard = zebra_test::init();

    let tx = mixed_transaction();
    let hash = tx.hash();
    let utxos = transparent::new_transaction_ordered_outputs(&tx, hash, 1, Height(10));

    assert_eq!(utxos.len(), 2);
    let legacy = &utxos[&transparent::OutPoint { hash, index: 0 }].utxo;
    assert!(!legacy.is_pq());
    assert_eq!(legacy.output, tx.outputs()[0]);

    let pq = &utxos[&transparent::OutPoint { hash, index: 1 }].utxo;
    assert!(pq.is_pq());
    assert_eq!(pq.pq_output(), Some(tx.pq_outputs()[0]));
    assert_eq!(
        pq.output.lock_script.as_raw_bytes(),
        transparent::PQ_COIN_LEGACY_SCRIPT,
        "a PQ coin looks unspendable to legacy code"
    );
    assert_eq!(pq.output.address(&Network::Mainnet), None);

    let spent: Vec<_> = tx.spent_outpoints().collect();
    assert_eq!(spent.len(), 2, "legacy and PQ inputs both spend coins");
    assert_eq!(spent[0], tx.inputs()[0].outpoint().expect("prevout"));
    assert_eq!(spent[1], tx.pq_inputs()[0].outpoint);
}

#[test]
fn created_utxo_numbers_pq_outputs_after_the_legacy_outputs() {
    let _init_guard = zebra_test::init();

    // One legacy output, so the PQ output has index 1 and index 2 is past the end.
    let tx = mixed_transaction();
    let height = Height(10);
    let created = |index| transparent::created_utxo(&tx, index, height, 1);

    assert_eq!(
        created(0),
        Some(transparent::OrderedUtxo::new(
            tx.outputs()[0].clone(),
            height,
            1
        ))
    );
    assert_eq!(
        created(1),
        Some(transparent::OrderedUtxo::new_pq(
            tx.pq_outputs()[0],
            height,
            1
        ))
    );
    assert_eq!(created(2), None);
    assert_eq!(created(u32::MAX), None);
}

#[test]
fn the_value_balance_counts_pq_coins_in_the_transparent_pool() {
    let _init_guard = zebra_test::init();

    let tx = mixed_transaction();
    let legacy_outpoint = tx.inputs()[0].outpoint().expect("prevout");
    let pq_outpoint = tx.pq_inputs()[0].outpoint;
    let utxos = HashMap::from([
        (
            legacy_outpoint,
            transparent::Utxo::new(output(6000), Height(1), false),
        ),
        (
            pq_outpoint,
            transparent::Utxo::new_pq(pq_output(7000, 5), Height(1), false),
        ),
    ]);

    // 6000 + 7000 spent, 5000 + 4000 created.
    let balance = tx.value_balance(&utxos).expect("in range");
    assert_eq!(i64::from(balance.transparent_amount()), 4000);

    let outputs = transparent::outputs_from_utxos(utxos);
    let balance = tx
        .transparent_value_balance_from_outputs(&outputs)
        .expect("in range");
    assert_eq!(i64::from(balance.transparent_amount()), 4000);
}

#[test]
fn pq_entries_count_as_transparent_inputs_and_outputs() {
    let _init_guard = zebra_test::init();

    let pq_only = Transaction::test_v7(
        Vec::new(),
        Vec::new(),
        vec![pq_input(2, 0, u32::MAX)],
        vec![pq_output(4000, 9)],
        LockTime::unlocked(),
        Height(20),
    );
    assert!(pq_only.has_transparent_inputs());
    assert!(pq_only.has_transparent_outputs());
    assert!(pq_only.inputs().is_empty() && pq_only.outputs().is_empty());

    // A coinbase spend into only PQ outputs is unshielded, so a network that requires coinbase
    // spends to be shielded disallows it.
    let spend_height = Height(1_000_000);
    assert_eq!(
        pq_only.coinbase_spend_restriction(&Network::Mainnet, spend_height),
        CoinbaseSpendRestriction::DisallowCoinbaseSpend
    );
}

#[test]
fn a_pq_input_sequence_number_turns_the_lock_time_on() {
    let _init_guard = zebra_test::init();

    let lock_time = LockTime::Height(Height(10));
    let locked = |legacy: bool, pq_sequence| {
        Transaction::test_v7(
            if legacy {
                vec![input(1, 0, u32::MAX)]
            } else {
                Vec::new()
            },
            vec![output(5000)],
            vec![pq_input(2, 0, pq_sequence)],
            Vec::new(),
            lock_time,
            Height(20),
        )
        .lock_time()
    };

    // The legacy input is final, so only the PQ input's sequence number can turn the lock on.
    assert_eq!(locked(true, 0), Some(lock_time));
    assert_eq!(locked(true, u32::MAX), None);

    // A transaction with only PQ inputs can use a lock time.
    assert_eq!(locked(false, 0), Some(lock_time));
    assert_eq!(locked(false, u32::MAX), None);
}

/// Replacing the legacy inputs, the legacy outputs or the expiry height of a V7 transaction keeps
/// its PQ inputs and outputs.
#[test]
fn rebuilding_a_v7_transaction_keeps_its_pq_entries() {
    let tx = mixed_transaction();
    let pq_inputs = tx.pq_inputs();
    let pq_outputs = tx.pq_outputs();

    let with_outputs = tx
        .clone()
        .with_transparent_outputs(vec![output(1), output(2)]);
    assert_eq!(with_outputs.outputs(), vec![output(1), output(2)]);
    assert_eq!(with_outputs.pq_inputs(), pq_inputs);
    assert_eq!(with_outputs.pq_outputs(), pq_outputs);

    let with_inputs = tx.clone().with_transparent_inputs(Vec::new());
    assert!(with_inputs.inputs().is_empty());
    assert_eq!(with_inputs.pq_inputs(), pq_inputs);
    assert_eq!(with_inputs.pq_outputs(), pq_outputs);

    let mut with_expiry = tx.clone();
    with_expiry.set_expiry_height(Height(30));
    assert_eq!(with_expiry.expiry_height(), Some(Height(30)));
    assert_eq!(with_expiry.inputs(), tx.inputs());
    assert_eq!(with_expiry.pq_inputs(), pq_inputs);
    assert_eq!(with_expiry.pq_outputs(), pq_outputs);
}

/// `Arbitrary` for [`transparent::Utxo`] samples both legacy and PQ coins, so property tests
/// that use it cover PQ coins.
#[test]
fn utxo_arbitrary_samples_pq_coins() {
    use proptest::{strategy::ValueTree, test_runner::TestRunner};

    let _init_guard = zebra_test::init();

    let mut runner = TestRunner::deterministic();
    let strategy = any::<transparent::Utxo>();
    let samples: Vec<_> = (0..256)
        .map(|_| strategy.new_tree(&mut runner).expect("valid").current())
        .collect();

    let pq: Vec<_> = samples.iter().filter(|utxo| utxo.is_pq()).collect();
    assert!(!pq.is_empty(), "no PQ coin in {} samples", samples.len());
    assert!(pq.len() < samples.len(), "no legacy coin in the samples");
    for utxo in pq {
        assert_eq!(
            utxo.output.lock_script.as_raw_bytes(),
            transparent::PQ_COIN_LEGACY_SCRIPT
        );
    }
}

proptest! {
    /// Legacy outputs have the indexes `0..n` and PQ outputs `n..n + m`, in both
    /// `new_transaction_ordered_outputs` and `created_utxo`.
    #[test]
    fn prop_utxo_outpoint_numbering_legacy_then_pq(
        legacy_count in 0usize..8,
        pq_count in 0usize..8,
        seed in any::<u8>(),
    ) {
        let _init_guard = zebra_test::init();

        let legacy_outputs: Vec<_> = (0..legacy_count)
            .map(|i| output(1_000 + i as i64))
            .collect();
        let pq_outputs: Vec<_> = (0..pq_count)
            .map(|j| pq_output(2_000 + j as i64, seed.wrapping_add(j as u8)))
            .collect();
        let tx = Transaction::test_v7(
            vec![input(1, 0, u32::MAX)],
            legacy_outputs.clone(),
            Vec::new(),
            pq_outputs.clone(),
            LockTime::unlocked(),
            Height(20),
        );

        let hash = tx.hash();
        let height = Height(10);
        let ordered = transparent::new_transaction_ordered_outputs(&tx, hash, 1, height);
        prop_assert_eq!(ordered.len(), legacy_count + pq_count);

        for (i, expected) in legacy_outputs.iter().enumerate() {
            let outpoint = transparent::OutPoint::from_usize(hash, i);
            let utxo = &ordered[&outpoint].utxo;
            prop_assert!(!utxo.is_pq());
            prop_assert_eq!(&utxo.output, expected);
            prop_assert_eq!(
                transparent::created_utxo(&tx, outpoint.index, height, 1),
                Some(ordered[&outpoint].clone())
            );
        }
        for (j, expected) in pq_outputs.iter().enumerate() {
            let outpoint = transparent::OutPoint::from_usize(hash, legacy_count + j);
            let utxo = &ordered[&outpoint].utxo;
            prop_assert!(utxo.is_pq());
            prop_assert_eq!(utxo.pq_output(), Some(*expected));
            prop_assert_eq!(
                transparent::created_utxo(&tx, outpoint.index, height, 1),
                Some(ordered[&outpoint].clone())
            );
        }

        let past_the_end = u32::try_from(legacy_count + pq_count).expect("small");
        prop_assert_eq!(transparent::created_utxo(&tx, past_the_end, height, 1), None);
    }
}
