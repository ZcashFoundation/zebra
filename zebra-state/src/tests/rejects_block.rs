//! Whether each kind of state error rejects the block itself, whoever sends it.
//!
//! The expected answers follow one rule. A block is rejected when it breaks a consensus rule by
//! itself or on its chain, when the operator invalidated it, or when it uses a frozen pool. It is
//! not rejected, by itself, when its body is not the one its header commits to, since another
//! copy can be right. It is not rejected for a duplicate, a state or service error, a full queue,
//! a stopped writer or a shutdown, a time ahead of this node's clock, a missing parent, a rejected
//! ancestor, a coin lookup that gave up, or an unexpected error.

use chrono::{DateTime, Utc};
use proptest::{
    arbitrary::Arbitrary,
    strategy::{Strategy, ValueTree},
    test_runner::TestRunner,
};

use zebra_chain::{
    amount,
    block::{self, Height},
    transaction,
    value_balance::{ValueBalance, ValueBalanceError},
};

use crate::{CommitBlockError, KnownBlock, ValidateContextError};

/// A value of `T` for a field whose value doesn't matter.
fn any<T: Arbitrary>() -> T {
    T::arbitrary()
        .new_tree(&mut TestRunner::deterministic())
        .expect("the strategy makes a value")
        .current()
}

fn height() -> Height {
    Height(10)
}

fn hash() -> block::Hash {
    block::Hash([7; 32])
}

fn tx_hash() -> transaction::Hash {
    transaction::Hash([8; 32])
}

fn amount_error() -> amount::Error {
    amount::Error::Constraint {
        value: -1,
        range: 0..=1,
    }
}

fn time() -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000, 0).expect("the timestamp is valid")
}

/// Checks the answer of each error in `table`, also when it comes in a commit error, and reports
/// every row that differs.
fn check(table: Vec<(&str, ValidateContextError, bool)>) {
    let mut wrong = Vec::new();
    for (name, error, rejects) in table {
        let answer = error.rejects_block();
        let committed = CommitBlockError::ValidateContextError(Box::new(error)).rejects_block();
        if answer != rejects || committed != rejects {
            wrong.push(format!(
                "{name}: expected {rejects}, the context error answers {answer}, the commit \
                 error answers {committed}"
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "these errors answer otherwise than the table:\n{}",
        wrong.join("\n")
    );
}

#[test]
fn context_errors_reject_the_block_as_the_table_says() {
    let _init_guard = zebra_test::init();

    use ValidateContextError::*;
    let yes = true;
    check(vec![
        (
            "BlockPreviouslyInvalidated",
            BlockPreviouslyInvalidated { block_hash: hash() },
            yes,
        ),
        (
            "TimeTooEarly",
            TimeTooEarly {
                candidate_time: time(),
                median_time_past: time(),
            },
            yes,
        ),
        (
            "InvalidDifficultyThreshold",
            InvalidDifficultyThreshold {
                difficulty_threshold: any(),
                expected_difficulty: any(),
            },
            yes,
        ),
        (
            "NonSequentialBlock",
            NonSequentialBlock {
                candidate_height: height(),
                parent_height: height(),
            },
            yes,
        ),
        (
            "DuplicateTransparentSpend",
            DuplicateTransparentSpend {
                outpoint: any(),
                location: "the same block",
            },
            yes,
        ),
        (
            "EarlyTransparentSpend",
            EarlyTransparentSpend { outpoint: any() },
            yes,
        ),
        (
            "TransparentSpendKindMismatch",
            TransparentSpendKindMismatch {
                outpoint: any(),
                pq_input: false,
            },
            yes,
        ),
        (
            "UnshieldedTransparentCoinbaseSpend",
            UnshieldedTransparentCoinbaseSpend { outpoint: any() },
            yes,
        ),
        (
            "ImmatureTransparentCoinbaseSpend",
            ImmatureTransparentCoinbaseSpend {
                outpoint: any(),
                spend_height: height(),
                min_spend_height: height(),
                created_height: height(),
            },
            yes,
        ),
        (
            "DuplicateSproutNullifier",
            DuplicateSproutNullifier {
                nullifier: any(),
                in_finalized_state: true,
            },
            yes,
        ),
        (
            "DuplicateSaplingNullifier",
            DuplicateSaplingNullifier {
                nullifier: any(),
                in_finalized_state: true,
            },
            yes,
        ),
        (
            "DuplicateOrchardNullifier",
            DuplicateOrchardNullifier {
                nullifier: any(),
                in_finalized_state: true,
            },
            yes,
        ),
        (
            "InvalidBlockCommitment",
            InvalidBlockCommitment(
                zebra_chain::block::CommitmentError::InvalidFinalSaplingRoot {
                    expected: [1; 32],
                    actual: [2; 32],
                },
            ),
            yes,
        ),
        (
            "UnknownSproutAnchor",
            UnknownSproutAnchor {
                anchor: any(),
                height: Some(height()),
                tx_index_in_block: Some(1),
                transaction_hash: tx_hash(),
            },
            yes,
        ),
        (
            "UnknownSaplingAnchor",
            UnknownSaplingAnchor {
                anchor: any(),
                height: Some(height()),
                tx_index_in_block: Some(1),
                transaction_hash: tx_hash(),
            },
            yes,
        ),
        (
            "UnknownOrchardAnchor",
            UnknownOrchardAnchor {
                anchor: any(),
                height: Some(height()),
                tx_index_in_block: Some(1),
                transaction_hash: tx_hash(),
            },
            yes,
        ),
        // The state isn't ready.
        ("NotReadyToBeCommitted", NotReadyToBeCommitted, !yes),
        // Too far above the median time of the block's chain: no clock of this node is involved.
        (
            "TimeTooLate",
            TimeTooLate {
                candidate_time: time(),
                block_time_max: time(),
            },
            yes,
        ),
        // The state has every ancestor of the block when it looks.
        (
            "MissingTransparentOutput",
            MissingTransparentOutput {
                outpoint: any(),
                location: "the state",
            },
            yes,
        ),
        (
            "NegativeRemainingTransactionValue",
            NegativeRemainingTransactionValue {
                amount_error: amount_error(),
                height: height(),
                tx_index_in_block: 1,
                transaction_hash: tx_hash(),
            },
            yes,
        ),
        (
            "CalculateRemainingTransactionValue",
            CalculateRemainingTransactionValue {
                amount_error: amount_error(),
                height: height(),
                tx_index_in_block: 1,
                transaction_hash: tx_hash(),
            },
            yes,
        ),
        (
            "CalculateTransactionValueBalances",
            CalculateTransactionValueBalances {
                value_balance_error: ValueBalanceError::Transparent(amount_error()),
                height: height(),
                tx_index_in_block: 1,
                transaction_hash: tx_hash(),
            },
            yes,
        ),
        (
            "CalculateBlockChainValueChange",
            CalculateBlockChainValueChange {
                value_balance_error: ValueBalanceError::Transparent(amount_error()),
                height: height(),
                block_hash: hash(),
                transaction_count: 1,
                spent_utxo_count: 1,
            },
            yes,
        ),
        (
            "AddValuePool",
            AddValuePool {
                value_balance_error: ValueBalanceError::Transparent(amount_error()),
                chain_value_pools: Box::new(ValueBalance::zero()),
                block_value_pool_change: Box::new(ValueBalance::zero()),
                height: Some(height()),
            },
            yes,
        ),
        (
            "NoteCommitmentTreeError",
            NoteCommitmentTreeError(
                zebra_chain::parallel::tree::NoteCommitmentTreeError::Sprout(
                    zebra_chain::sprout::tree::NoteCommitmentTreeError::FullTree,
                ),
            ),
            yes,
        ),
        // The body is not the one the header commits to: another copy can be right.
        (
            "InvalidBlockCommitment(auth data)",
            InvalidBlockCommitment(
                zebra_chain::block::CommitmentError::InvalidChainHistoryBlockTxAuthCommitment {
                    expected: [1; 32],
                    actual: [2; 32],
                },
            ),
            !yes,
        ),
        // Below the finalized tip: a missing parent on this node's chains.
        (
            "OrphanedBlock",
            OrphanedBlock {
                candidate_height: height(),
                finalized_tip_height: height(),
            },
            !yes,
        ),
        // A rejected ancestor.
        (
            "AncestorRejected",
            AncestorRejected {
                ancestor_hash: hash(),
                source: Box::new(BlockPreviouslyInvalidated { block_hash: hash() }),
            },
            !yes,
        ),
    ]);
}

#[test]
fn commit_errors_reject_the_block_as_the_table_says() {
    let _init_guard = zebra_test::init();

    let table = [
        // A duplicate.
        (
            "Duplicate",
            CommitBlockError::Duplicate {
                hash_or_height: None,
                location: KnownBlock::BestChain,
            },
            false,
        ),
        // A stopped writer.
        ("WriteTaskExited", CommitBlockError::WriteTaskExited, false),
        // A full queue.
        ("OrphanQueueFull", CommitBlockError::OrphanQueueFull, false),
    ];
    for (name, error, rejects) in table {
        assert_eq!(error.rejects_block(), rejects, "{name}");
    }
}
