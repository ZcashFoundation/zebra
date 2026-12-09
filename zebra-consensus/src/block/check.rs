//! Consensus check functions

use std::{collections::HashSet, sync::Arc};

use chrono::{DateTime, Utc};

use zebra_chain::{
    amount::{Amount, DeferredPoolBalanceChange, NonNegative},
    block::{Block, Hash, Header, Height},
    parameters::{
        subsidy::{self, CoinbaseTransactionError},
        Network, NetworkUpgrade,
    },
    transaction::{self, Transaction},
    work::{
        difficulty::{ExpandedDifficulty, ParameterDifficulty as _},
        equihash,
    },
};

use crate::{block::ShieldedActionCounts, error::*};

/// Checks if there is exactly one coinbase transaction in `Block`,
/// and if that coinbase transaction is the first transaction in the block.
/// Returns the coinbase transaction is successful.
///
/// > A transaction that has a single transparent input with a null prevout field,
/// > is called a coinbase transaction. Every block has a single coinbase
/// > transaction as the first transaction in the block.
///
/// <https://zips.z.cash/protocol/protocol.pdf#coinbasetransactions>
///
/// A V7 transaction is a coinbase transaction if it has a coinbase bundle, whatever its inputs
/// are:
///
/// > A v7 transaction is a coinbase transaction if and only if its `mEffectBundles` map contains
/// > an entry with `bundleType = CoinbaseBundleId`.
///
/// <https://zips.z.cash/zip-0248#coinbase-identification-and-metadata>
///
/// > Exactly one transaction in a block MUST be a coinbase transaction, and it MUST be the first
/// > transaction in the block.
///
/// <https://zips.z.cash/zip-0248#cross-bundle-and-chain-context-rules>
pub fn coinbase_is_first(block: &Block) -> Result<Arc<transaction::Transaction>, BlockError> {
    // # Consensus
    //
    // > A block MUST have at least one transaction
    //
    // <https://zips.z.cash/protocol/protocol.pdf#blockheader>
    let first = block
        .transactions
        .first()
        .ok_or(BlockError::NoTransactions)?;
    // > The first transaction in a block MUST be a coinbase transaction,
    // > and subsequent transactions MUST NOT be coinbase transactions.
    //
    // <https://zips.z.cash/protocol/protocol.pdf#blockheader>
    //
    // > A transaction that has a single transparent input with a null prevout
    // > field, is called a coinbase transaction.
    //
    // <https://zips.z.cash/protocol/protocol.pdf#coinbasetransactions>
    let mut rest = block.transactions.iter().skip(1);
    if !first.is_coinbase() {
        Err(TransactionError::CoinbasePosition)?;
    }
    // The coinbase bundle of a V7 coinbase transaction can state a height above the largest one
    // that Zebra supports. Such a block has no height, and callers use the height of a block
    // that passes this check.
    if first.coinbase_height().is_none() {
        Err(BlockError::MissingHeight(block.hash()))?;
    }
    // > A transparent input in a non-coinbase transaction MUST NOT have a null prevout
    //
    // <https://zips.z.cash/protocol/protocol.pdf#txnconsensus>
    //
    // This also rejects a later V7 coinbase, which has no null prevout. No fee is checked for a
    // coinbase, and the subsidy checks only look at the first transaction, so a second one would
    // create value.
    if !rest.all(|tx| tx.is_valid_non_coinbase()) {
        Err(TransactionError::CoinbaseAfterFirst)?;
    }

    Ok(first.clone())
}

/// Returns `Ok(ExpandedDifficulty)` if the`difficulty_threshold` of `header` is at least as difficult as
/// the target difficulty limit for `network` (PoWLimit)
///
/// If the header difficulty threshold is invalid, returns an error containing `height` and `hash`.
pub fn difficulty_threshold_is_valid(
    header: &Header,
    network: &Network,
    height: &Height,
    hash: &Hash,
) -> Result<ExpandedDifficulty, BlockError> {
    let difficulty_threshold = header
        .difficulty_threshold
        .to_expanded()
        .ok_or(BlockError::InvalidDifficulty(*height, *hash))?;

    // Note: the comparison in this function is a u256 integer comparison, like
    // zcashd and bitcoin. Greater values represent *less* work.

    // The PowLimit check is part of `Threshold()` in the spec, but it doesn't
    // actually depend on any previous blocks.
    if difficulty_threshold > network.target_difficulty_limit() {
        Err(BlockError::TargetDifficultyLimit(
            *height,
            *hash,
            difficulty_threshold,
            network.clone(),
            network.target_difficulty_limit(),
        ))?;
    }

    Ok(difficulty_threshold)
}

/// Returns `Ok(())` if `hash` passes:
///   - the target difficulty limit for `network` (PoWLimit), and
///   - the difficulty filter,
///
/// based on the fields in `header`.
///
/// If the block is invalid, returns an error containing `height` and `hash`.
pub fn difficulty_is_valid(
    header: &Header,
    network: &Network,
    height: &Height,
    hash: &Hash,
) -> Result<(), BlockError> {
    let difficulty_threshold = difficulty_threshold_is_valid(header, network, height, hash)?;

    // Note: the comparison in this function is a u256 integer comparison, like
    // zcashd and bitcoin. Greater values represent *less* work.

    // # Consensus
    //
    // > The block MUST pass the difficulty filter.
    //
    // https://zips.z.cash/protocol/protocol.pdf#blockheader
    //
    // The difficulty filter is also context-free.
    if hash > &difficulty_threshold {
        Err(BlockError::DifficultyFilter(
            *height,
            *hash,
            difficulty_threshold,
            network.clone(),
        ))?;
    }

    Ok(())
}

/// Returns `Ok(())` if the `EquihashSolution` is valid for `header`
pub fn equihash_solution_is_valid(header: &Header) -> Result<(), equihash::Error> {
    // # Consensus
    //
    // > `solution` MUST represent a valid Equihash solution.
    //
    // https://zips.z.cash/protocol/protocol.pdf#blockheader
    header.solution.check(header)
}

/// Returns `Ok()` with the deferred pool balance change of the coinbase transaction if the block
/// subsidy in `block` is valid for `network`
///
/// See [`zebra_chain::parameters::subsidy::subsidy_is_valid`].
pub fn subsidy_is_valid(
    block: &Block,
    net: &Network,
    expected_block_subsidy: Amount<NonNegative>,
) -> Result<DeferredPoolBalanceChange, BlockError> {
    subsidy::subsidy_is_valid(block, net, expected_block_subsidy).map_err(subsidy_block_error)
}

/// Returns `Ok(())` if the miner fees consensus rule is valid.
///
/// See [`zebra_chain::parameters::subsidy::miner_fees_are_valid`].
pub fn miner_fees_are_valid(
    coinbase_tx: &Transaction,
    height: Height,
    block_miner_fees: Amount<NonNegative>,
    expected_block_subsidy: Amount<NonNegative>,
    expected_deferred_pool_balance_change: DeferredPoolBalanceChange,
    network: &Network,
) -> Result<(), BlockError> {
    subsidy::miner_fees_are_valid(
        coinbase_tx,
        height,
        block_miner_fees,
        expected_block_subsidy,
        expected_deferred_pool_balance_change,
        network,
    )
    .map_err(subsidy_block_error)
}

/// Converts a [`CoinbaseTransactionError`] from the subsidy checks into the [`BlockError`] the
/// block verifier reports for it.
fn subsidy_block_error(error: CoinbaseTransactionError) -> BlockError {
    match error {
        CoinbaseTransactionError::Subsidy(error) => error.into(),
        error => BlockError::Other(error.to_string()),
    }
}

/// Returns `Ok(())` if `header.time` is less than or equal to
/// 2 hours in the future, according to the node's local clock (`now`).
///
/// This is a non-deterministic rule, as clocks vary over time, and
/// between different nodes.
///
/// "In addition, a full validator MUST NOT accept blocks with nTime
/// more than two hours in the future according to its clock. This
/// is not strictly a consensus rule because it is nondeterministic,
/// and clock time varies between nodes. Also note that a block that
/// is rejected by this rule at a given point in time may later be
/// accepted." [§7.5][7.5]
///
/// [7.5]: https://zips.z.cash/protocol/protocol.pdf#blockheader
///
/// If the header time is invalid, returns an error containing `height` and `hash`.
pub fn time_is_valid_at(
    header: &Header,
    now: DateTime<Utc>,
    height: &Height,
    hash: &Hash,
) -> Result<(), zebra_chain::block::BlockTimeError> {
    header.time_is_valid_at(now, height, hash)
}

/// Check Merkle root validity.
///
/// `transaction_hashes` is a precomputed list of transaction hashes.
///
/// # Consensus rules:
///
/// - A SHA-256d hash in internal byte order. The merkle root is derived from the
///   hashes of all transactions included in this block, ensuring that none of
///   those transactions can be modified without modifying the header. [7.6]
///
/// # Panics
///
/// - If block does not have a coinbase transaction.
///
/// [ZIP-244]: https://zips.z.cash/zip-0244
/// [7.1]: https://zips.z.cash/protocol/nu5.pdf#txnencodingandconsensus
/// [7.6]: https://zips.z.cash/protocol/nu5.pdf#blockheader
pub fn merkle_root_validity(
    network: &Network,
    block: &Block,
    transaction_hashes: &[transaction::Hash],
) -> Result<(), BlockError> {
    let merkle_root = transaction_hashes.iter().cloned().collect();

    if block.header.merkle_root != merkle_root {
        return Err(BlockError::BadMerkleRoot {
            actual: merkle_root,
            expected: block.header.merkle_root,
        });
    }

    // Bitcoin's transaction Merkle trees are malleable, allowing blocks with
    // duplicate transactions to have the same Merkle root as blocks without
    // duplicate transactions.
    //
    // Collecting into a HashSet deduplicates, so this checks that there are no
    // duplicate transaction hashes, preventing Merkle root malleability.
    //
    // ## Full Block Validation
    //
    // Duplicate transactions should cause a block to be
    // rejected, as duplicate transactions imply that the block contains a
    // double-spend. As a defense-in-depth, however, we also check that there
    // are no duplicate transaction hashes.
    //
    // ## Checkpoint Validation
    //
    // To prevent malleability (CVE-2012-2459), we also need to check
    // whether the transaction hashes are unique.
    if transaction_hashes.len() != transaction_hashes.iter().collect::<HashSet<_>>().len() {
        return Err(BlockError::DuplicateTransaction);
    }

    // # Security
    //
    // The block's network upgrade comes from its coinbase height, which a peer can rewrite. Check
    // that the transactions are the ones the header commits to first, so a body that doesn't match
    // its header is reported as a mismatch, whatever height it claims.
    //
    // TODO: deduplicate zebra-chain and zebra-consensus errors (#2908)
    block
        .check_transaction_network_upgrade_consistency(network)
        .map_err(|_| BlockError::WrongTransactionConsensusBranchId)?;

    Ok(())
}

/// Returns `Ok(())` if `block`'s header commits to `height`, the height that its coinbase
/// transaction states.
///
/// The block hash commits to the header, and the header commits to the transaction IDs through
/// its Merkle root, so callers must also check [`merkle_root_validity()`] before trusting `height`.
///
/// Before V5, the coinbase input script that holds the height is part of the transaction ID. In
/// V5 and V6 it is authorizing data, which the transaction ID doesn't commit to ([ZIP 244]), so a
/// peer can rewrite the height without changing the block hash. But a V5 or later transaction ID
/// commits to the expiry height, which must equal the block height in every valid coinbase that
/// can have that version:
///
/// > [NU5 onward] The nExpiryHeight field of a coinbase transaction MUST be equal to its block
/// > height.
///
/// <https://zips.z.cash/protocol/protocol.pdf#txnconsensus>
///
/// A V7 coinbase transaction states its height in its coinbase bundle, which is effecting data,
/// so its transaction ID commits to it ([ZIP 248]). It needs no rule of its own here: it is also
/// checked for an expiry height equal to `height`, which every valid V7 coinbase has.
///
/// # Security
///
/// This checks every V5 or later coinbase, whatever `height` is. The consensus check in
/// [`crate::transaction::check::coinbase_expiry_height()`] decides whether the rule applies from
/// the block height, so it can't check that height. A rewritten NU5 coinbase that claims a pre-NU5
/// height would skip it, and only be rejected later for its consensus branch ID, an error that
/// doesn't show the body was forged.
///
/// [ZIP 244]: https://zips.z.cash/zip-0244
/// [ZIP 248]: https://zips.z.cash/zip-0248#coinbase-bundle
pub fn coinbase_height_is_committed(block: &Block, height: Height) -> Result<(), BlockError> {
    let coinbase = block
        .transactions
        .first()
        .ok_or(BlockError::NoTransactions)?;

    if coinbase.version() < 5 {
        return Ok(());
    }

    let expiry_height = coinbase.expiry_height();
    if expiry_height != Some(height) {
        return Err(TransactionError::CoinbaseExpiryBlockHeight {
            expiry_height,
            block_height: height,
            transaction_hash: coinbase.hash(),
        }
        .into());
    }

    Ok(())
}

/// Returns `Ok(())` if `block`'s header commits to its transaction IDs, and to the height that
/// its coinbase transaction states, if it has one.
///
/// A peer that serves a requested block hash can send any body with the header. This shows
/// whether the body's coinbase height is the block's real height, without any state, so it works
/// for a block whose parent isn't known. It catches every change to a transaction ID, and a
/// rewritten height in a V5 or later coinbase. It doesn't check that the block is valid, or catch
/// other changes to V5 authorizing data, or duplicated transactions, which keep the coinbase.
///
/// It hashes the transaction IDs into a Merkle root. The IDs are computed when the block is
/// deserialized, so this costs much less than deserializing the block. But the block verifiers
/// compute the same root, so only call it before using a block's height without verifying the
/// block.
pub fn body_matches_header(block: &Block) -> Result<(), BlockError> {
    // A peer can send a body without transactions, which has no Merkle root, so no header can
    // commit to it.
    if block.transactions.is_empty() {
        return Err(BlockError::NoTransactions);
    }

    let merkle_root = block.transactions.iter().map(|tx| tx.hash()).collect();

    if block.header.merkle_root != merkle_root {
        return Err(BlockError::BadMerkleRoot {
            actual: merkle_root,
            expected: block.header.merkle_root,
        });
    }

    match block.coinbase_height() {
        Some(height) => coinbase_height_is_committed(block, height),
        None => Ok(()),
    }
}

/// Checks the [ZIP 218] per-pool and global shielded action limits for `block`.
///
/// # Consensus
///
/// > For each block at height `height` where `IsNU7Activated(height)`, the following limits MUST
/// > be satisfied:
/// >
/// > - The total number of Orchard actions across all transactions in the block MUST NOT exceed
/// >   `OrchardProtocolBlockActionLimit`.
/// > - The total number of Ironwood actions across all transactions in the block MUST NOT exceed
/// >   `OrchardProtocolBlockActionLimit`.
/// > - The total number of Sapling inputs and outputs across all transactions in the block MUST
/// >   NOT exceed `SaplingBlockIOLimit`.
/// > - The total number of Sprout JoinSplits across all transactions in the block MUST NOT exceed
/// >   `SproutBlockJoinSplitLimit`.
/// >
/// > In addition to the per-pool limits, the total shielded cost across all pools in a block MUST
/// > NOT exceed `GlobalShieldedBudget`.
///
/// The global shielded cost counts each Sprout JoinSplit twice, because each JoinSplit produces
/// two shielded outputs.
///
/// These limits bound the worst-case block verification time and the worst-case compact sync
/// bandwidth that lightweight wallets must download, so they are checked before the block's
/// proofs are queued for verification.
///
/// [ZIP 218]: https://zips.z.cash/zip-0218
pub fn shielded_action_limits_are_valid(
    block: &Block,
    network: &Network,
    height: Height,
    hash: Hash,
) -> Result<(), BlockError> {
    if NetworkUpgrade::current(network, height) < NetworkUpgrade::Nu7 {
        return Ok(());
    }

    let counts = block
        .transactions
        .iter()
        .map(|transaction| ShieldedActionCounts::from_transaction(transaction))
        .fold(ShieldedActionCounts::default(), |acc, counts| {
            acc.saturating_add(counts)
        });

    if let Some((pool, count, limit)) = counts.exceeded_limit() {
        Err(BlockError::TooManyShieldedActions {
            height,
            hash,
            pool,
            count,
            limit,
        })?;
    }

    Ok(())
}
