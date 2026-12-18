//! Whether each kind of verifier error rejects the block itself, whoever sends it.
//!
//! The expected answers follow one rule. A block is rejected when it breaks a consensus rule by
//! itself or on its chain, when the operator invalidated it, or when it uses a frozen pool. It is
//! not rejected, by itself, when its body is not the one its header commits to, since another
//! copy can be right. It is not rejected for a duplicate, a state or service error, a full queue,
//! a stopped writer or a shutdown, a time ahead of this node's clock, a missing parent, a rejected
//! ancestor, a coin lookup that gave up, an unexpected error, or an error that only the mempool
//! gives.
//!
//! The errors of the state are checked in `zebra-state`, where they can be built.

use chrono::{DateTime, Utc};
use proptest::{
    arbitrary::Arbitrary,
    strategy::{Strategy, ValueTree},
    test_runner::TestRunner,
};

use zebra_chain::{
    block::{self, BlockTimeError, Height},
    parameters::{subsidy::SubsidyError, NetworkUpgrade},
    shielded_pool::ShieldedPool,
    transaction, transparent,
};
use zebra_consensus::{error::TransactionError, BlockError, RouterError, VerifyBlockError};
use zebra_state::{CommitBlockError, KnownBlock};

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

fn outpoint() -> transparent::OutPoint {
    any()
}

fn time() -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000, 0).expect("the timestamp is valid")
}

/// Checks the answer of each error in `table`, through every error type that can carry it up to
/// the router, and reports every row that differs.
fn check(table: Vec<(&str, VerifyBlockError, bool)>) {
    let mut wrong = Vec::new();
    for (name, error, rejects) in table {
        let answer = error.rejects_block();
        let routed = RouterError::Block {
            source: Box::new(error),
        }
        .rejects_block();
        if answer != rejects || routed != rejects {
            wrong.push(format!(
                "{name}: expected {rejects}, the block error answers {answer}, the router error \
                 answers {routed}"
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "these errors answer otherwise than the table:\n{}",
        wrong.join("\n")
    );
}

fn tx(error: TransactionError) -> VerifyBlockError {
    VerifyBlockError::Transaction(error)
}

fn blk(error: BlockError) -> VerifyBlockError {
    VerifyBlockError::Block { source: error }
}

#[test]
fn transaction_errors_reject_the_block_as_the_table_says() {
    let _init_guard = zebra_test::init();

    use TransactionError::*;
    let yes = true;
    check(vec![
        ("CoinbasePosition", tx(CoinbasePosition), yes),
        ("CoinbaseAfterFirst", tx(CoinbaseAfterFirst), yes),
        ("CoinbaseHasJoinSplit", tx(CoinbaseHasJoinSplit), yes),
        ("CoinbaseHasSpend", tx(CoinbaseHasSpend), yes),
        (
            "CoinbaseHasOutputPreHeartwood",
            tx(CoinbaseHasOutputPreHeartwood),
            yes,
        ),
        (
            "CoinbaseHasEnableSpendsOrchard",
            tx(CoinbaseHasEnableSpendsOrchard),
            yes,
        ),
        (
            "CoinbaseHasEnableSpendsIronwood",
            tx(CoinbaseHasEnableSpendsIronwood),
            yes,
        ),
        (
            "CoinbaseHasOrchardActions",
            tx(CoinbaseHasOrchardActions),
            yes,
        ),
        (
            "CoinbaseHasSaplingOutputs",
            tx(CoinbaseHasSaplingOutputs),
            yes,
        ),
        (
            "OrchardHasEnableCrossAddress",
            tx(OrchardHasEnableCrossAddress),
            yes,
        ),
        (
            "CoinbaseOutputsNotDecryptable",
            tx(CoinbaseOutputsNotDecryptable),
            yes,
        ),
        (
            "NonCoinbaseHasCoinbaseInput",
            tx(NonCoinbaseHasCoinbaseInput),
            yes,
        ),
        ("NotCoinbase", tx(NotCoinbase), yes),
        (
            "LockedUntilAfterBlockHeight",
            tx(LockedUntilAfterBlockHeight(height())),
            yes,
        ),
        (
            "LockedUntilAfterBlockTime",
            tx(LockedUntilAfterBlockTime(time())),
            yes,
        ),
        (
            "CoinbaseExpiryBlockHeight",
            tx(CoinbaseExpiryBlockHeight {
                expiry_height: Some(height()),
                block_height: height(),
                transaction_hash: tx_hash(),
            }),
            // The body is not the one the header commits to.
            !yes,
        ),
        (
            "MaximumExpiryHeight",
            tx(MaximumExpiryHeight {
                expiry_height: height(),
                is_coinbase: false,
                block_height: height(),
                transaction_hash: tx_hash(),
            }),
            yes,
        ),
        (
            "ExpiredTransaction",
            tx(ExpiredTransaction {
                expiry_height: height(),
                block_height: height(),
                transaction_hash: tx_hash(),
            }),
            yes,
        ),
        ("Subsidy", tx(Subsidy(SubsidyError::NoCoinbase)), yes),
        ("WrongVersion", tx(WrongVersion), yes),
        (
            "UnsupportedByNetworkUpgrade",
            tx(UnsupportedByNetworkUpgrade(4, NetworkUpgrade::Nu5)),
            yes,
        ),
        ("NoInputs", tx(NoInputs), yes),
        ("NoOutputs", tx(NoOutputs), yes),
        ("BadBalance", tx(BadBalance), yes),
        ("SmallOrder", tx(SmallOrder), yes),
        ("Groth16", tx(Groth16("proof".into())), yes),
        (
            "MalformedGroth16",
            tx(MalformedGroth16("proof".into())),
            yes,
        ),
        (
            "SaplingVerificationFailed",
            tx(SaplingVerificationFailed),
            yes,
        ),
        ("Halo2VerificationFailed", tx(Halo2VerificationFailed), yes),
        ("BothVPubsNonZero", tx(BothVPubsNonZero), yes),
        ("DisabledAddToSproutPool", tx(DisabledAddToSproutPool), yes),
        (
            "NegativeOrchardValueBalance",
            tx(NegativeOrchardValueBalance),
            yes,
        ),
        (
            "NegativeSaplingValueBalance",
            tx(NegativeSaplingValueBalance),
            yes,
        ),
        (
            "DuplicateTransparentSpend",
            tx(DuplicateTransparentSpend(outpoint())),
            yes,
        ),
        (
            "DuplicateSproutNullifier",
            tx(DuplicateSproutNullifier(any())),
            yes,
        ),
        (
            "DuplicateSaplingNullifier",
            tx(DuplicateSaplingNullifier(any())),
            yes,
        ),
        (
            "DuplicateOrchardNullifier",
            tx(DuplicateOrchardNullifier(any())),
            yes,
        ),
        ("NotEnoughOrchardFlags", tx(NotEnoughOrchardFlags), yes),
        ("NotEnoughIronwoodFlags", tx(NotEnoughIronwoodFlags), yes),
        (
            "TooManyShieldedActions",
            tx(TooManyShieldedActions {
                pool: "orchard",
                count: 2,
                limit: 1,
            }),
            // Only the mempool gives it.
            !yes,
        ),
        (
            "LegacyInputSpendsPqCoin",
            tx(LegacyInputSpendsPqCoin { input_index: 0 }),
            yes,
        ),
        (
            "PqInputSpendsLegacyCoin",
            tx(PqInputSpendsLegacyCoin { pq_input_index: 0 }),
            yes,
        ),
        ("WrongConsensusBranchId", tx(WrongConsensusBranchId), yes),
        (
            "MissingConsensusBranchId",
            tx(MissingConsensusBranchId),
            yes,
        ),
        ("OrchardProofSize", tx(OrchardProofSize), yes),
        ("IronwoodProofSize", tx(IronwoodProofSize), yes),
        ("V7ConsensusRule", tx(V7ConsensusRule("rule".into())), yes),
        ("SpentValueDeltaMismatch", tx(SpentValueDeltaMismatch), yes),
        ("V7NsmAddsValue", tx(V7NsmAddsValue), yes),
        (
            "FrozenShieldedPool",
            tx(FrozenShieldedPool {
                pool: ShieldedPool::Orchard,
                freeze_height: height(),
            }),
            yes,
        ),
        // A missing coin can be a slow lookup.
        (
            "TransparentInputNotFound",
            tx(TransparentInputNotFound),
            !yes,
        ),
        // An unexpected error.
        (
            "InternalDowncastError",
            tx(InternalDowncastError("unexpected".into())),
            !yes,
        ),
        // Standardness rules are the mempool's, not consensus rules.
        (
            "NonStandardScriptSigSize",
            tx(NonStandardScriptSigSize {
                input_index: 0,
                size: 2_000,
            }),
            !yes,
        ),
        (
            "NonStandardScriptSigNotPushOnly",
            tx(NonStandardScriptSigNotPushOnly { input_index: 0 }),
            !yes,
        ),
        ("NonStandardInputs", tx(NonStandardInputs), !yes),
        (
            "NonStandardSigops",
            tx(NonStandardSigops { sigops: 10_000 }),
            !yes,
        ),
        (
            "NonStandardTransactionSize",
            tx(NonStandardTransactionSize { size: 1_000_000 }),
            !yes,
        ),
        // Errors that only the mempool gives.
        ("CoinbaseInMempool", tx(CoinbaseInMempool), !yes),
        (
            "ValidateMempoolLockTimeError",
            tx(ValidateMempoolLockTimeError("locked".into())),
            !yes,
        ),
        // Unexpected errors.
        ("Io", tx(Io("unexpected".into())), !yes),
        ("Other", tx(Other("unexpected".into())), !yes),
    ]);
}

#[test]
fn block_errors_reject_the_block_as_the_table_says() {
    let _init_guard = zebra_test::init();

    use BlockError::*;
    let yes = true;
    check(vec![
        // The body is not the one the header commits to.
        ("NoTransactions", blk(NoTransactions), !yes),
        (
            "BadMerkleRoot",
            blk(BadMerkleRoot {
                actual: any(),
                expected: any(),
            }),
            !yes,
        ),
        ("DuplicateTransaction", blk(DuplicateTransaction), !yes),
        ("MissingHeight", blk(MissingHeight(hash())), yes),
        ("MaxHeight", blk(MaxHeight(height(), hash(), height())), yes),
        (
            "InvalidDifficulty",
            blk(InvalidDifficulty(height(), hash())),
            yes,
        ),
        (
            "WrongTransactionConsensusBranchId",
            blk(WrongTransactionConsensusBranchId),
            yes,
        ),
        (
            "TooManyShieldedActions",
            blk(TooManyShieldedActions {
                height: height(),
                hash: hash(),
                pool: "orchard",
                count: 2,
                limit: 1,
            }),
            yes,
        ),
        (
            "TooManyTransparentSignatureOperations",
            blk(TooManyTransparentSignatureOperations {
                height: height(),
                hash: hash(),
                sigops: 1_000_000,
            }),
            yes,
        ),
        (
            "Transaction(DuplicateTransparentSpend)",
            blk(Transaction(TransactionError::DuplicateTransparentSpend(
                outpoint(),
            ))),
            yes,
        ),
        // A duplicate.
        (
            "AlreadyInChain",
            blk(AlreadyInChain(hash(), KnownBlock::BestChain)),
            !yes,
        ),
        (
            "Transaction(TransparentInputNotFound)",
            blk(Transaction(TransactionError::TransparentInputNotFound)),
            !yes,
        ),
        // An unexpected error.
        ("Other", blk(Other("unexpected".into())), !yes),
    ]);
}

#[test]
fn verify_block_errors_reject_the_block_as_the_table_says() {
    let _init_guard = zebra_test::init();

    let yes = true;
    check(vec![
        (
            "Subsidy",
            VerifyBlockError::Subsidy(SubsidyError::FundingStreamNotFound),
            yes,
        ),
        // A state or service error.
        (
            "Depth",
            VerifyBlockError::Depth {
                source: "the state is busy".into(),
                hash: hash(),
            },
            !yes,
        ),
        (
            "StateService",
            VerifyBlockError::StateService {
                source: "the state is busy".into(),
                hash: hash(),
            },
            !yes,
        ),
        // A time ahead of this node's clock.
        (
            "Time",
            VerifyBlockError::Time(BlockTimeError::InvalidBlockTime(
                time(),
                height(),
                hash(),
                time(),
            )),
            !yes,
        ),
        // A duplicate.
        (
            "Commit(Duplicate)",
            VerifyBlockError::Commit(CommitBlockError::Duplicate {
                hash_or_height: None,
                location: KnownBlock::BestChain,
            }),
            !yes,
        ),
        // A full queue.
        (
            "Commit(OrphanQueueFull)",
            VerifyBlockError::Commit(CommitBlockError::OrphanQueueFull),
            !yes,
        ),
    ]);
}
