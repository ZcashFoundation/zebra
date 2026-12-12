//! Mempool transaction storage.
//!
//! The main struct [`Storage`] holds verified and rejected transactions.
//! [`Storage`] is effectively the data structure of the mempool. Convenient methods to
//! manage it are included.
//!
//! [`Storage`] does not expose a service so it can only be used by other code directly.
//! Only code inside the [`crate::components::mempool`] module has access to it.

use std::{
    collections::{HashMap, HashSet},
    mem::size_of,
    sync::Arc,
    time::Duration,
};

use thiserror::Error;

use zcash_script::solver;
use zebra_chain::{
    block::{self, Height},
    transaction::{self, Hash, Transaction, UnminedTx, UnminedTxId, VerifiedUnminedTx},
    transparent,
};
use zebra_node_services::mempool::TransactionDependencies;

use self::{
    eviction_list::EvictionList,
    verified_set::{EvictedTxs, VerifiedSet},
};
use super::{
    config, downloads::TransactionDownloadVerifyError, pending_outputs::PendingOutputs,
    MempoolError,
};

#[cfg(any(test, feature = "proptest-impl"))]
use proptest_derive::Arbitrary;

#[cfg(test)]
pub mod tests;

mod eviction_list;
mod policy;
mod verified_set;

/// The size limit for mempool transaction rejection lists per [ZIP-401].
///
/// > The size of RecentlyEvicted SHOULD never exceed `eviction_memory_entries`
/// > entries, which is the constant 40000.
///
/// We use the specified value for all lists for consistency.
///
/// [ZIP-401]: https://zips.z.cash/zip-0401#specification
pub(crate) const MAX_EVICTION_MEMORY_ENTRIES: usize = 40_000;

/// Transactions rejected based on transaction authorizing data (scripts, proofs, signatures),
/// or lock times. These rejections are only valid for the current tip.
///
/// Each committed block clears these rejections, because new blocks can supply missing inputs.
/// It keeps the transactions refused for their shielded pool, which no block changes.
#[derive(Error, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(any(test, feature = "proptest-impl"), derive(Arbitrary))]
#[allow(dead_code)]
pub enum ExactTipRejectionError {
    /// Skip this variant in proptest because `TransactionError` is a large enum
    /// that causes stack overflow during arbitrary value generation.
    #[error("transaction did not pass consensus validation: {0}")]
    #[cfg_attr(any(test, feature = "proptest-impl"), proptest(skip))]
    FailedVerification(#[from] zebra_consensus::error::TransactionError),
    #[error("transaction did not pass standard validation: {0}")]
    FailedStandard(#[from] NonStandardTransactionError),
}

/// Transactions rejected based only on their effects (spends, outputs, transaction header).
/// These rejections are only valid for the current tip.
///
/// Each committed block clears these rejections, because new blocks can evict other transactions.
#[derive(Error, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(any(test, feature = "proptest-impl"), derive(Arbitrary))]
#[allow(dead_code)]
pub enum SameEffectsTipRejectionError {
    #[error(
        "transaction rejected because another transaction in the mempool has already spent some of \
        its inputs"
    )]
    SpendConflict,

    #[error(
        "transaction rejected because it spends missing outputs from \
        another transaction in the mempool"
    )]
    MissingOutput,
}

/// Transactions rejected based only on their effects (spends, outputs, transaction header).
/// These rejections are valid while the current chain continues to grow.
///
/// Rollbacks and network upgrades clear these rejections, because they can lower the tip height,
/// or change the consensus rules.
#[derive(Error, Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(any(test, feature = "proptest-impl"), derive(Arbitrary))]
#[allow(dead_code)]
pub enum SameEffectsChainRejectionError {
    #[error("best chain tip has reached transaction expiry height")]
    Expired,

    #[error("transaction inputs were spent, or nullifiers were revealed, in the best chain")]
    DuplicateSpend,

    #[error("transaction was committed to the best chain")]
    Mined,

    /// Otherwise valid transaction removed from mempool due to [ZIP-401] random
    /// eviction.
    ///
    /// Consensus rule:
    /// > The txid (rather than the wtxid ...) is used even for version 5 transactions
    ///
    /// [ZIP-401]: https://zips.z.cash/zip-0401#specification
    #[error("transaction evicted from the mempool due to ZIP-401 denial of service limits")]
    RandomlyEvicted,
}

/// Storage error that combines all other specific error types.
#[derive(Error, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(any(test, feature = "proptest-impl"), derive(Arbitrary))]
#[allow(dead_code)]
pub enum RejectionError {
    #[error(transparent)]
    ExactTip(#[from] ExactTipRejectionError),
    #[error(transparent)]
    SameEffectsTip(#[from] SameEffectsTipRejectionError),
    #[error(transparent)]
    SameEffectsChain(#[from] SameEffectsChainRejectionError),
    #[error(transparent)]
    NonStandardTransaction(#[from] NonStandardTransactionError),
}

/// Non-standard transaction error.
#[derive(Error, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(any(test, feature = "proptest-impl"), derive(Arbitrary))]
pub enum NonStandardTransactionError {
    #[error(
        "transaction exceeds the {} byte standard size limit",
        policy::MAX_STANDARD_TX_SIZE
    )]
    TransactionTooLarge,
    #[error("transaction is dust")]
    IsDust,
    #[error("transaction scriptSig is too large")]
    ScriptSigTooLarge,
    #[error("transaction scriptSig is not push-only")]
    ScriptSigNotPushOnly,
    #[error("transaction scriptPubKey is non-standard")]
    ScriptPubKeyNonStandard,
    #[error("transaction has a bare multisig output")]
    BareMultiSig,
    #[error("transaction has multiple OP_RETURN outputs")]
    MultiOpReturn,
    #[error("transaction has an OP_RETURN output that exceeds the size limit")]
    DataCarrierTooLarge,
    #[error("transaction has too many signature operations")]
    TooManySigops,
    #[error("transaction has non-standard inputs")]
    NonStandardInputs,
    #[error("transaction uses the {0} pool, which mempool.reject_shielded_pools refuses")]
    #[cfg_attr(any(test, feature = "proptest-impl"), proptest(skip))]
    RejectedShieldedPool(config::ShieldedPool),
}

/// Checks that a transaction's serialized size does not exceed [`policy::MAX_STANDARD_TX_SIZE`]
/// ([ZIP 273]).
///
/// This limit applies to all mempool transactions, including those without post-quantum inputs.
/// The mempool runs this before verification, and again when it stores a transaction.
///
/// [ZIP 273]: https://zips.z.cash/zip-0273#relay-policy
pub(crate) fn check_standard_transaction_size(
    tx: &UnminedTx,
) -> Result<(), NonStandardTransactionError> {
    if tx.size > policy::MAX_STANDARD_TX_SIZE {
        return Err(NonStandardTransactionError::TransactionTooLarge);
    }

    Ok(())
}

/// Checks that a transaction's outputs are standard, like the output checks in zcashd's
/// `IsStandardTx()`:
/// <https://github.com/zcash/zcash/blob/v6.11.0/src/policy/policy.cpp#L108-L132>
///
/// The mempool runs this before verification, and again when it stores a transaction.
pub(crate) fn check_standard_outputs(
    transaction: &Transaction,
    max_datacarrier_bytes: u32,
) -> Result<(), NonStandardTransactionError> {
    // Rule: outputs must be standard script kinds, with special handling for OP_RETURN.
    let mut data_out_count = 0u32;

    for output in transaction.outputs() {
        let lock_script = &output.lock_script;
        let script_len = lock_script.as_raw_bytes().len();

        match policy::standard_script_kind(lock_script) {
            // Rule: output script must be standard (P2PKH/P2SH/P2PK/multisig/OP_RETURN).
            None => return Err(NonStandardTransactionError::ScriptPubKeyNonStandard),
            Some(solver::ScriptKind::NullData { .. }) => {
                // Rule: OP_RETURN script size is limited.
                // Cast is safe: u32 always fits in usize on 32-bit and 64-bit platforms.
                if script_len > max_datacarrier_bytes as usize {
                    return Err(NonStandardTransactionError::DataCarrierTooLarge);
                }
                // Rule: count OP_RETURN outputs to enforce the one-output limit.
                data_out_count += 1;
            }
            Some(solver::ScriptKind::MultiSig { pubkeys, .. }) => {
                // Rule: multisig must be at most 3-of-3 for standardness.
                // Note: This check is technically subsumed by the unconditional BareMultiSig
                // rejection below, but we keep it to distinguish the two error reasons
                // (ScriptPubKeyNonStandard for >3 keys vs BareMultiSig for valid multisig).
                if pubkeys.len() > policy::MAX_STANDARD_MULTISIG_PUBKEYS {
                    return Err(NonStandardTransactionError::ScriptPubKeyNonStandard);
                }
                // Rule: bare multisig outputs are non-standard (fIsBareMultisigStd = false).
                return Err(NonStandardTransactionError::BareMultiSig);
            }
            Some(_) => {
                // Rule: non-OP_RETURN outputs must not be dust.
                if output.is_dust() {
                    return Err(NonStandardTransactionError::IsDust);
                }
            }
        }
    }

    // Rule: only one OP_RETURN output is permitted.
    if data_out_count > 1 {
        return Err(NonStandardTransactionError::MultiOpReturn);
    }

    // Rule: post-quantum (PQ) outputs must not be dust. The legacy dust formula, applied to the
    // 42 bytes of a PQ output, makes a PQ output below 57 zatoshis dust.
    if transaction
        .pq_outputs()
        .iter()
        .any(transparent::PqOutput::is_dust)
    {
        return Err(NonStandardTransactionError::IsDust);
    }

    Ok(())
}

/// Represents a set of transactions that have been removed from the mempool, either because
/// they were mined, or because they were invalidated by another transaction that was mined.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemovedTransactionIds {
    /// A list of ids for transactions that were removed mined onto the best chain.
    pub mined: HashSet<UnminedTxId>,
    /// A list of ids for transactions that were invalidated by other transactions
    /// that were mined onto the best chain.
    pub invalidated: HashSet<UnminedTxId>,
}

impl RemovedTransactionIds {
    /// Returns the total number of transactions that were removed from the mempool.
    pub fn total_len(&self) -> usize {
        self.mined.len() + self.invalidated.len()
    }
}

/// Hold mempool verified and rejected mempool transactions.
pub struct Storage {
    /// The set of verified transactions in the mempool.
    verified: VerifiedSet,

    /// The set of outpoints with pending requests for their associated transparent::Output.
    pub(super) pending_outputs: PendingOutputs,

    /// The set of transactions rejected due to bad authorizations, or for other
    /// reasons, and their rejection reasons. These rejections only apply to the
    /// current tip, except for the transactions refused for their shielded pool.
    ///
    /// Only transactions with the exact [`UnminedTxId`] are invalid.
    tip_rejected_exact: HashMap<UnminedTxId, ExactTipRejectionError>,

    /// A set of transactions rejected for their effects, and their rejection
    /// reasons. These rejections only apply to the current tip.
    ///
    /// Any transaction with the same [`transaction::Hash`] is invalid.
    tip_rejected_same_effects: HashMap<transaction::Hash, SameEffectsTipRejectionError>,

    /// Sets of transactions rejected for their effects, keyed by rejection reason.
    /// These rejections apply until a rollback or network upgrade.
    ///
    /// Any transaction with the same [`transaction::Hash`] is invalid.
    ///
    /// An [`EvictionList`] is used for both randomly evicted and expired
    /// transactions, even if it is only needed for the evicted ones. This was
    /// done just to simplify the existing code; there is no harm in having a
    /// timeout for expired transactions too since re-checking expired
    /// transactions is cheap.
    // If this code is ever refactored and the lists are split in different
    // fields, then we can use an `EvictionList` just for the evicted list.
    chain_rejected_same_effects: HashMap<SameEffectsChainRejectionError, EvictionList>,

    /// Transparent and PQ outpoints newly created and left unspent by the latest mined tip block.
    ///
    /// Used to avoid caching a false `TransparentInputNotFound` tip rejection when an in-flight
    /// child missed its parent in state right before the parent was mined.
    tip_mined_unspent_outpoints: HashSet<transparent::OutPoint>,

    /// The mempool transaction eviction age limit.
    /// Same as [`config::Config::eviction_memory_time`].
    eviction_memory_time: Duration,

    /// Max total cost of the verified mempool set, beyond which transactions
    /// are evicted to make room.
    tx_cost_limit: u64,

    /// Maximum allowed size of OP_RETURN scripts, in bytes.
    max_datacarrier_bytes: u32,
}

impl Drop for Storage {
    fn drop(&mut self) {
        self.clear();
    }
}

impl Storage {
    #[allow(clippy::field_reassign_with_default)]
    pub(crate) fn new(config: &config::Config) -> Self {
        Self {
            tx_cost_limit: config.tx_cost_limit,
            eviction_memory_time: config.eviction_memory_time,
            max_datacarrier_bytes: config
                .max_datacarrier_bytes
                .unwrap_or(config::DEFAULT_MAX_DATACARRIER_BYTES),
            verified: Default::default(),
            pending_outputs: Default::default(),
            tip_rejected_exact: Default::default(),
            tip_rejected_same_effects: Default::default(),
            chain_rejected_same_effects: Default::default(),
            tip_mined_unspent_outpoints: Default::default(),
        }
    }

    /// Check and reject non-standard transaction.
    ///
    /// Zcashd defines non-consensus standard transaction checks in
    /// <https://github.com/zcash/zcash/blob/v6.11.0/src/policy/policy.cpp#L58-L135>
    ///
    /// This checks are applied before inserting a transaction in `AcceptToMemoryPool`:
    /// <https://github.com/zcash/zcash/blob/v6.11.0/src/main.cpp#L1819>
    ///
    /// Currently, we implement: maximum standard transaction size, per-transaction sigops limit,
    /// standard input script checks, input scriptSig size/push-only checks, standard output script
    /// checks (including OP_RETURN limits), and dust checks.
    ///
    /// For post-quantum (PQ) inputs and outputs, we implement the relay policy of [ZIP 273]:
    /// the 320,000-byte limit on the size of a whole transaction (for every transaction), the PQ
    /// input script size limit, PQ checks in the sigops limit, PQ output dust checks, and spends
    /// of PQ outputs of unmined transactions.
    ///
    /// [ZIP 273]: https://zips.z.cash/zip-0273
    fn reject_if_non_standard_tx(&mut self, tx: &VerifiedUnminedTx) -> Result<(), MempoolError> {
        use zcash_script::script::{self, Evaluable as _};

        if let Err(rejection_error) = check_standard_transaction_size(&tx.transaction) {
            return self.reject_non_standard(tx, rejection_error);
        }

        let transaction = tx.transaction.transaction.as_ref();
        let spent_outputs = &tx.spent_outputs;

        for input in transaction.inputs() {
            let unlock_script = match input {
                transparent::Input::PrevOut { unlock_script, .. } => unlock_script,
                transparent::Input::Coinbase { .. } => continue,
            };

            // Rule: scriptSig size must be within the standard limit.
            if unlock_script.as_raw_bytes().len() > policy::MAX_STANDARD_SCRIPTSIG_SIZE {
                return self
                    .reject_non_standard(tx, NonStandardTransactionError::ScriptSigTooLarge);
            }

            let code = script::Code(unlock_script.as_raw_bytes().to_vec());
            // Rule: scriptSig must be push-only.
            if !code.is_push_only() {
                return self
                    .reject_non_standard(tx, NonStandardTransactionError::ScriptSigNotPushOnly);
            }
        }

        // Rule: post-quantum (PQ) input scripts must be within the standard PQ size limit. The
        // legacy size and push-only rules above don't apply to PQ inputs.
        if transaction
            .pq_unlock_scripts()
            .any(|script| script.len() > policy::MAX_STANDARD_PQ_SCRIPTSIG_SIZE)
        {
            return self.reject_non_standard(tx, NonStandardTransactionError::ScriptSigTooLarge);
        }

        if !spent_outputs.is_empty() {
            // Validate that spent_outputs aligns with transparent inputs.
            if transaction.inputs().len() != spent_outputs.len() {
                tracing::warn!(
                    inputs = transaction.inputs().len(),
                    spent_outputs = spent_outputs.len(),
                    "spent_outputs length mismatch, rejecting as non-standard"
                );
                return self
                    .reject_non_standard(tx, NonStandardTransactionError::NonStandardInputs);
            }

            // Rule: all transparent inputs must pass `AreInputsStandard()` checks:
            // https://github.com/zcash/zcash/blob/v6.11.0/src/policy/policy.cpp#L137
            if !policy::are_inputs_standard(transaction, spent_outputs) {
                return self
                    .reject_non_standard(tx, NonStandardTransactionError::NonStandardInputs);
            }

            // Rule: per-transaction sigops (legacy + P2SH) must not exceed the limit.
            // zcashd sums GetLegacySigOpCount + GetP2SHSigOpCount for AcceptToMemoryPool:
            // https://github.com/zcash/zcash/blob/v6.11.0/src/main.cpp#L1819
            let total_sigops = tx.block_sigop_count();
            if total_sigops > policy::MAX_STANDARD_TX_SIGOPS {
                return self.reject_non_standard(tx, NonStandardTransactionError::TooManySigops);
            }
        } else {
            // No legacy spent outputs (e.g. a shielded-only transaction, or one whose inputs are
            // all PQ). The P2SH count holds only the signature checks of PQ inputs, so check the
            // total.
            if tx.block_sigop_count() > policy::MAX_STANDARD_TX_SIGOPS {
                return self.reject_non_standard(tx, NonStandardTransactionError::TooManySigops);
            }
        }

        if let Err(rejection_error) =
            check_standard_outputs(transaction, self.max_datacarrier_bytes)
        {
            return self.reject_non_standard(tx, rejection_error);
        }

        Ok(())
    }

    /// Rejects a transaction as non-standard, caches the rejection, and returns the mempool error.
    ///
    /// Note: The returned error is `MempoolError::NonStandardTransaction`, while the cached
    /// rejection (via `reject()`) is stored as
    /// `ExactTipRejectionError::FailedStandard`. Callers that later check
    /// `rejection_error()` will get `MempoolError::StorageExactTip(FailedStandard(...))`.
    fn reject_non_standard(
        &mut self,
        tx: &VerifiedUnminedTx,
        rejection_error: NonStandardTransactionError,
    ) -> Result<(), MempoolError> {
        self.reject(tx.transaction.id, rejection_error.clone().into());
        Err(MempoolError::NonStandardTransaction(rejection_error))
    }

    /// Insert a [`VerifiedUnminedTx`] into the mempool, caching any rejections.
    ///
    /// Accepts the [`VerifiedUnminedTx`] being inserted and `spent_mempool_outpoints`,
    /// a list of transparent inputs of the provided [`VerifiedUnminedTx`] that were found
    /// as newly created transparent outputs in the mempool during transaction verification.
    ///
    /// Returns an error if the mempool's verified transactions or rejection caches
    /// prevent this transaction from being inserted.
    /// These errors should not be propagated to peers, because the transactions are valid.
    ///
    /// If inserting this transaction evicts other transactions, the randomly selected victim is
    /// tracked as [`SameEffectsChainRejectionError::RandomlyEvicted`], and any transitively
    /// evicted dependents are tracked for the current tip as
    /// [`SameEffectsTipRejectionError::MissingOutput`].
    #[allow(clippy::unwrap_in_result)]
    pub fn insert(
        &mut self,
        tx: VerifiedUnminedTx,
        spent_mempool_outpoints: Vec<transparent::OutPoint>,
        height: Option<Height>,
    ) -> Result<UnminedTxId, MempoolError> {
        self.insert_and_evict(tx, spent_mempool_outpoints, height).0
    }

    /// Insert a [`VerifiedUnminedTx`] into the mempool, caching any rejections, and return
    /// both the insertion outcome for `tx` and the IDs of any **previously stored** transactions
    /// that were evicted during this call (excluding `tx` itself if `tx` was immediately evicted).
    #[allow(clippy::unwrap_in_result)]
    pub(super) fn insert_and_evict(
        &mut self,
        tx: VerifiedUnminedTx,
        spent_mempool_outpoints: Vec<transparent::OutPoint>,
        height: Option<Height>,
    ) -> (Result<UnminedTxId, MempoolError>, HashSet<UnminedTxId>) {
        // # Security
        //
        // This method must call `reject`, rather than modifying the rejection lists directly.
        let unmined_tx_id = tx.transaction.id;
        let tx_id = unmined_tx_id.mined_id();

        // First, check if we have a cached rejection for this transaction.
        if let Some(error) = self.rejection_error(&unmined_tx_id) {
            tracing::trace!(
                ?tx_id,
                ?error,
                stored_transaction_count = ?self.verified.transaction_count(),
                "returning cached error for transaction",
            );

            return (Err(error), HashSet::new());
        }

        // If `tx` is already in the mempool, we don't change anything.
        //
        // Security: transactions must not get refreshed by new queries,
        // because that allows malicious peers to keep transactions live forever.
        if self.verified.contains(&tx_id) {
            tracing::trace!(
                ?tx_id,
                stored_transaction_count = ?self.verified.transaction_count(),
                "returning InMempool error for transaction that is already in the mempool",
            );

            return (Err(MempoolError::InMempool), HashSet::new());
        }

        // Check that the transaction is standard.
        if let Err(error) = self.reject_if_non_standard_tx(&tx) {
            return (Err(error), HashSet::new());
        }

        // Then, we try to insert into the pool. If this fails the transaction is rejected.
        let mut result = Ok(unmined_tx_id);
        if let Err(rejection_error) = self.verified.insert(tx, spent_mempool_outpoints, height) {
            tracing::debug!(
                ?tx_id,
                ?rejection_error,
                stored_transaction_count = ?self.verified.transaction_count(),
                "insertion error for transaction",
            );

            // We could return here, but we still want to check the mempool size
            self.reject(unmined_tx_id, rejection_error.clone().into());
            result = Err(rejection_error.into());
        }

        let mut evicted_previously_admitted = HashSet::new();

        // Once inserted, we evict transactions over the pool size limit per [ZIP-401];
        //
        // > On receiving a transaction: (...)
        // > Calculate its cost. If the total cost of transactions in the mempool including this
        // > one would `exceed mempooltxcostlimit`, then the node MUST repeatedly call
        // > EvictTransaction (with the new transaction included as a candidate to evict) until the
        // > total cost does not exceed `mempooltxcostlimit`.
        //
        // 'EvictTransaction' is equivalent to [`VerifiedSet::evict_one()`] in
        // our implementation.
        //
        // [ZIP-401]: https://zips.z.cash/zip-0401
        while self.verified.total_cost() > self.tx_cost_limit {
            // > EvictTransaction MUST do the following:
            // > Select a random transaction to evict, with probability in direct proportion to
            // > eviction weight. (...) Remove it from the mempool.
            let EvictedTxs {
                primary,
                dependents,
            } = self
                .verified
                .evict_one()
                .expect("verified set is non-empty because total_cost exceeds tx_cost_limit");

            // > Add the txid and the current time to RecentlyEvicted, dropping the oldest entry in
            // > RecentlyEvicted if necessary to keep it to at most `eviction_memory_entries entries`.
            //
            // Only the randomly selected primary victim is added to ZIP-401 `RecentlyEvicted`.
            // Transitively evicted 0-conf dependents were removed only because their ancestor's
            // unmined output left the mempool, so they receive a tip-scoped `MissingOutput`
            // rejection that clears on the next block.
            let primary_id = primary.transaction.id;
            self.reject(
                primary_id,
                SameEffectsChainRejectionError::RandomlyEvicted.into(),
            );
            if primary_id == unmined_tx_id {
                result = Err(SameEffectsChainRejectionError::RandomlyEvicted.into());
            } else {
                evicted_previously_admitted.insert(primary_id);
            }

            for dependent in dependents {
                let dependent_id = dependent.transaction.id;
                self.reject(
                    dependent_id,
                    SameEffectsTipRejectionError::MissingOutput.into(),
                );
                if dependent_id == unmined_tx_id {
                    result = Err(SameEffectsTipRejectionError::MissingOutput.into());
                } else {
                    evicted_previously_admitted.insert(dependent_id);
                }
            }
        }

        if result.is_ok() && !self.pending_outputs.is_empty() {
            if let Some(inserted_tx) = self.verified.transactions().get(&tx_id) {
                for (index, output) in
                    transparent::created_outputs(&inserted_tx.transaction.transaction)
                {
                    let outpoint = transparent::OutPoint::from_usize(tx_id, index);
                    self.pending_outputs.respond(&outpoint, output);
                }
            }
        }

        (result, evicted_previously_admitted)
    }

    /// Remove transactions from the mempool via exact [`UnminedTxId`].
    ///
    /// For v5 transactions, transactions are matched by WTXID, using both the:
    /// - non-malleable transaction ID, and
    /// - authorizing data hash.
    ///
    /// This matches the exact transaction, with identical blockchain effects, signatures, and proofs.
    ///
    /// Returns the number of transactions which were removed.
    ///
    /// Removes from the 'verified' set, if present.
    /// Maintains the order in which the other unmined transactions have been inserted into the mempool.
    ///
    /// Does not add or remove from the 'rejected' tracking set.
    #[allow(dead_code)]
    pub fn remove_exact(&mut self, exact_wtxids: &HashSet<UnminedTxId>) -> usize {
        self.verified
            .remove_all_that(|tx| exact_wtxids.contains(&tx.transaction.id))
            .len()
    }

    /// Clears a list of mined transaction ids from the verified set's tracked transaction dependencies.
    pub fn clear_mined_dependencies(&mut self, mined_ids: &HashSet<transaction::Hash>) {
        self.verified.clear_mined_dependencies(mined_ids);
    }

    /// Reject and remove transactions from the mempool via non-malleable [`transaction::Hash`].
    /// - For v5 transactions, transactions are matched by TXID,
    ///   using only the non-malleable transaction ID.
    ///   This matches any transaction with the same effect on the blockchain state,
    ///   even if its signatures and proofs are different.
    /// - Returns the number of transactions which were removed.
    /// - Removes from the 'verified' set, if present.
    ///   Maintains the order in which the other unmined transactions have been inserted into the mempool.
    /// - Prunes `pending_outputs` of any closed channels.
    ///
    /// Reject and remove transactions from the mempool that contain any spent outpoints or revealed
    /// nullifiers from the passed in `transactions`.
    ///
    /// Returns the number of transactions that were removed.
    pub fn reject_and_remove_same_effects(
        &mut self,
        mined_ids: &HashSet<transaction::Hash>,
        transactions: Vec<Arc<Transaction>>,
    ) -> RemovedTransactionIds {
        let computed_hashes: Vec<transaction::Hash> = if mined_ids.is_empty() {
            Vec::new()
        } else {
            transactions.iter().map(|tx| tx.hash()).collect()
        };
        self.reject_and_remove_same_effects_with_hashes(mined_ids, &computed_hashes, transactions)
    }

    /// Like [`Self::reject_and_remove_same_effects`], reusing precomputed `transaction_hashes`
    /// aligned with `transactions` when available.
    pub(super) fn reject_and_remove_same_effects_with_hashes(
        &mut self,
        mined_ids: &HashSet<transaction::Hash>,
        transaction_hashes: &[transaction::Hash],
        transactions: Vec<Arc<Transaction>>,
    ) -> RemovedTransactionIds {
        let removed_mined = self
            .verified
            .remove_all_that(|tx| mined_ids.contains(&tx.transaction.id.mined_id()));

        let spent_outpoints: HashSet<_> = transactions
            .iter()
            .flat_map(|tx| tx.spent_outpoints())
            .collect();
        self.tip_mined_unspent_outpoints = if mined_ids.is_empty() {
            HashSet::new()
        } else {
            transactions
                .iter()
                .enumerate()
                .filter_map(|(tx_idx, tx)| {
                    let tx_id = transaction_hashes
                        .get(tx_idx)
                        .copied()
                        .unwrap_or_else(|| tx.hash());
                    mined_ids.contains(&tx_id).then_some((tx_id, tx))
                })
                .flat_map(|(tx_id, tx)| {
                    transparent::created_outputs(tx)
                        .map(move |(index, _)| transparent::OutPoint::from_usize(tx_id, index))
                })
                .filter(|outpoint| !spent_outpoints.contains(outpoint))
                .collect()
        };
        let sprout_nullifiers: HashSet<_> = transactions
            .iter()
            .flat_map(|tx| tx.sprout_nullifiers().collect::<Vec<_>>())
            .collect();
        let sapling_nullifiers: HashSet<_> = transactions
            .iter()
            .flat_map(|tx| tx.sapling_nullifiers().collect::<Vec<_>>())
            .collect();
        let orchard_nullifiers: HashSet<_> = transactions
            .iter()
            .flat_map(|tx| tx.orchard_nullifiers().collect::<Vec<_>>())
            .collect();
        let ironwood_nullifiers: HashSet<_> = transactions
            .iter()
            .flat_map(|transaction| transaction.ironwood_nullifiers())
            .collect();

        let duplicate_spend_ids: HashSet<_> = self
            .verified
            .transactions()
            .values()
            .map(|tx| (tx.transaction.id, &tx.transaction.transaction))
            .filter_map(|(tx_id, tx)| {
                (tx.spent_outpoints()
                    .any(|outpoint| spent_outpoints.contains(&outpoint))
                    || tx
                        .sprout_nullifiers()
                        .any(|nf| sprout_nullifiers.contains(&nf))
                    || tx
                        .sapling_nullifiers()
                        .any(|nf| sapling_nullifiers.contains(&nf))
                    || tx
                        .orchard_nullifiers()
                        .any(|nf| orchard_nullifiers.contains(&nf))
                    || tx
                        .ironwood_nullifiers()
                        .any(|nf| ironwood_nullifiers.contains(&nf)))
                .then_some(tx_id)
            })
            .collect();

        let removed_duplicate_spend = self
            .verified
            .remove_all_that(|tx| duplicate_spend_ids.contains(&tx.transaction.id));

        for &mined_id in mined_ids {
            self.reject(
                // the reject and rejection_error fns that store and check `SameEffectsChainRejectionError`s
                // only use the mined id, so using `Legacy` ids will apply to v5 transactions as well.
                UnminedTxId::Legacy(mined_id),
                SameEffectsChainRejectionError::Mined.into(),
            );
        }

        for duplicate_spend_id in duplicate_spend_ids {
            self.reject(
                duplicate_spend_id,
                SameEffectsChainRejectionError::DuplicateSpend.into(),
            );
        }

        self.pending_outputs.prune();

        RemovedTransactionIds {
            mined: removed_mined,
            invalidated: removed_duplicate_spend,
        }
    }

    /// Clears the whole mempool storage.
    #[allow(dead_code)]
    pub fn clear(&mut self) {
        self.verified.clear();
        self.tip_rejected_exact.clear();
        self.pending_outputs.clear();
        self.tip_rejected_same_effects.clear();
        self.chain_rejected_same_effects.clear();
        self.tip_mined_unspent_outpoints.clear();
        self.update_rejected_metrics();
    }

    /// Clears rejections that only apply to the current tip.
    ///
    /// Keeps the transactions refused for their shielded pool: the node refuses them until it
    /// restarts, and forgetting them would download each of them again after every block.
    /// [`Self::limit_rejection_list_memory()`] still bounds how many are kept.
    pub fn clear_tip_rejections(&mut self) {
        self.tip_rejected_exact.retain(|_, error| {
            matches!(
                error,
                ExactTipRejectionError::FailedStandard(
                    NonStandardTransactionError::RejectedShieldedPool(_)
                )
            )
        });
        self.tip_rejected_same_effects.clear();
        self.update_rejected_metrics();
    }

    /// Clears rejections that only apply to the current tip.
    ///
    /// # Security
    ///
    /// This method must be called at the end of every method that adds rejections.
    /// Otherwise, peers could make our reject lists use a lot of RAM.
    fn limit_rejection_list_memory(&mut self) {
        // These lists are an optimisation - it's ok to totally clear them as needed.
        if self.tip_rejected_exact.len() > MAX_EVICTION_MEMORY_ENTRIES {
            self.tip_rejected_exact.clear();
        }
        if self.tip_rejected_same_effects.len() > MAX_EVICTION_MEMORY_ENTRIES {
            self.tip_rejected_same_effects.clear();
        }
        // `chain_rejected_same_effects` limits its size by itself
        self.update_rejected_metrics();
    }

    /// Returns the set of [`UnminedTxId`]s in the mempool.
    pub fn tx_ids(&self) -> impl Iterator<Item = UnminedTxId> + '_ {
        self.transactions().values().map(|tx| tx.transaction.id)
    }

    /// Returns a reference to the [`HashMap`] of [`VerifiedUnminedTx`]s in the verified set.
    ///
    /// Each [`VerifiedUnminedTx`] contains an [`UnminedTx`],
    /// and adds extra fields from the transaction verifier result.
    pub fn transactions(&self) -> &HashMap<transaction::Hash, VerifiedUnminedTx> {
        self.verified.transactions()
    }

    /// Returns a reference to the [`TransactionDependencies`] in the verified set.
    pub fn transaction_dependencies(&self) -> &TransactionDependencies {
        self.verified.transaction_dependencies()
    }

    /// Returns a [`transparent::CreatedOutput`] created by a mempool transaction for the provided
    /// [`transparent::OutPoint`] if one exists, or None otherwise.
    pub fn created_output(
        &self,
        outpoint: &transparent::OutPoint,
    ) -> Option<transparent::CreatedOutput> {
        self.verified.created_output(outpoint)
    }

    /// Returns true if a tx in the set has spent the output at the provided outpoint.
    pub fn has_spent_outpoint(&self, outpoint: &transparent::OutPoint) -> bool {
        self.verified.has_spent_outpoint(outpoint)
    }

    /// Returns the number of transactions in the mempool.
    #[allow(dead_code)]
    pub fn transaction_count(&self) -> usize {
        self.verified.transaction_count()
    }

    /// Returns the cost of the transactions in the mempool, according to ZIP-401.
    #[allow(dead_code)]
    pub fn total_cost(&self) -> u64 {
        self.verified.total_cost()
    }

    /// Returns the total serialized size of the verified transactions in the set.
    ///
    /// See [`VerifiedSet::total_serialized_size()`] for details.
    pub fn total_serialized_size(&self) -> usize {
        self.verified.total_serialized_size()
    }

    /// Returns the set of [`UnminedTx`]es with exactly matching `tx_ids` in the
    /// mempool.
    ///
    /// This matches the exact transaction, with identical blockchain effects,
    /// signatures, and proofs.
    pub fn transactions_exact(
        &self,
        tx_ids: HashSet<UnminedTxId>,
    ) -> impl Iterator<Item = &UnminedTx> {
        tx_ids.into_iter().filter_map(|tx_id| {
            self.transactions()
                .get(&tx_id.mined_id())
                .filter(|tx| tx.transaction.id == tx_id)
                .map(|tx| &tx.transaction)
        })
    }

    /// Returns the set of [`UnminedTx`]es with matching [`transaction::Hash`]es
    /// in the mempool.
    ///
    /// This matches transactions with the same effects, regardless of
    /// [`transaction::AuthDigest`].
    pub fn transactions_same_effects(
        &self,
        tx_ids: HashSet<Hash>,
    ) -> impl Iterator<Item = &UnminedTx> {
        self.verified
            .transactions()
            .iter()
            .filter(move |(tx_id, _)| tx_ids.contains(tx_id))
            .map(|(_, tx)| &tx.transaction)
    }

    /// Returns a transaction and the transaction ids of its dependencies, if it is in the verified set.
    pub fn transaction_with_deps(
        &self,
        tx_id: transaction::Hash,
    ) -> Option<(VerifiedUnminedTx, HashSet<transaction::Hash>)> {
        let tx = self.verified.transactions().get(&tx_id).cloned()?;
        let deps = self
            .verified
            .transaction_dependencies()
            .dependencies()
            .get(&tx_id)
            .cloned()
            .unwrap_or_default();

        Some((tx, deps))
    }

    /// Returns `true` if a transaction exactly matching an [`UnminedTxId`] is in
    /// the mempool.
    ///
    /// This matches the exact transaction, with identical blockchain effects,
    /// signatures, and proofs.
    pub fn contains_transaction_exact(&self, tx_id: &transaction::Hash) -> bool {
        self.verified.contains(tx_id)
    }

    /// Returns the number of rejected [`UnminedTxId`]s or [`transaction::Hash`]es.
    ///
    /// Transactions on multiple rejected lists are counted multiple times.
    #[allow(dead_code)]
    pub fn rejected_transaction_count(&mut self) -> usize {
        self.tip_rejected_exact.len()
            + self.tip_rejected_same_effects.len()
            + self
                .chain_rejected_same_effects
                .iter_mut()
                .map(|(_, map)| map.len())
                .sum::<usize>()
    }

    /// Add a transaction to the rejected list for the given reason.
    pub fn reject(&mut self, tx_id: UnminedTxId, reason: RejectionError) {
        match reason {
            RejectionError::ExactTip(e) => {
                self.tip_rejected_exact.insert(tx_id, e);
            }
            RejectionError::SameEffectsTip(e) => {
                let mined_id = tx_id.mined_id();
                self.tip_rejected_same_effects.insert(mined_id, e);
                self.pending_outputs.cancel(&mined_id);
            }
            RejectionError::SameEffectsChain(e) => {
                let mined_id = tx_id.mined_id();
                let eviction_memory_time = self.eviction_memory_time;
                self.chain_rejected_same_effects
                    .entry(e)
                    .or_insert_with(|| {
                        EvictionList::new(MAX_EVICTION_MEMORY_ENTRIES, eviction_memory_time)
                    })
                    .insert(mined_id);
                self.pending_outputs.cancel(&mined_id);
            }
            RejectionError::NonStandardTransaction(e) => {
                // Non-standard transactions are rejected based on their exact
                // transaction data.
                self.tip_rejected_exact
                    .insert(tx_id, ExactTipRejectionError::from(e));
            }
        }
        self.limit_rejection_list_memory();
    }

    /// Returns the rejection error if a transaction matching an [`UnminedTxId`]
    /// is in any mempool rejected list.
    ///
    /// This matches transactions based on each rejection list's matching rule.
    ///
    /// Returns an arbitrary error if the transaction is in multiple lists.
    pub fn rejection_error(&self, txid: &UnminedTxId) -> Option<MempoolError> {
        if let Some(error) = self.tip_rejected_exact.get(txid) {
            return Some(error.clone().into());
        }

        if let Some(error) = self.tip_rejected_same_effects.get(&txid.mined_id()) {
            return Some(error.clone().into());
        }

        for (error, set) in self.chain_rejected_same_effects.iter() {
            if set.contains_key(&txid.mined_id()) {
                return Some(error.clone().into());
            }
        }

        None
    }

    /// Returns the set of [`UnminedTxId`]s matching `tx_ids` in the rejected list.
    ///
    /// This matches transactions based on each rejection list's matching rule.
    pub fn rejected_transactions(
        &self,
        tx_ids: HashSet<UnminedTxId>,
    ) -> impl Iterator<Item = UnminedTxId> + '_ {
        tx_ids
            .into_iter()
            .filter(move |txid| self.contains_rejected(txid))
    }

    /// Returns `true` if any transaction with `tx_id` (regardless of authorization digest)
    /// is currently rejected for the current tip or chain.
    pub(super) fn is_rejected_same_effects(&self, tx_id: &transaction::Hash) -> bool {
        self.tip_rejected_same_effects.contains_key(tx_id)
            || self
                .chain_rejected_same_effects
                .values()
                .any(|set| set.contains_key(tx_id))
    }

    /// Returns `true` if a transaction matching the supplied [`UnminedTxId`] is in
    /// the mempool rejected list.
    ///
    /// This matches transactions based on each rejection list's matching rule.
    pub fn contains_rejected(&self, txid: &UnminedTxId) -> bool {
        self.rejection_error(txid).is_some()
    }

    /// Add a transaction that failed download and verification to the rejected list
    /// if needed, depending on the reason for the failure.
    #[allow(dead_code)]
    pub fn reject_if_needed(&mut self, tx_id: UnminedTxId, e: TransactionDownloadVerifyError) {
        let current_tip = match &e {
            TransactionDownloadVerifyError::Invalid { expected_tip, .. } => *expected_tip,
            _ => None,
        };
        self.reject_if_needed_at_tip(tx_id, e, current_tip, None);
    }

    /// Add a transaction that failed download and verification to the rejected list if needed,
    /// skipping tip-scoped consensus rejections whose verification ran against a stale chain tip
    /// or missed inputs that were concurrently mined onto the current tip.
    pub(super) fn reject_if_needed_at_tip(
        &mut self,
        tx_id: UnminedTxId,
        e: TransactionDownloadVerifyError,
        current_tip: Option<(Height, block::Hash)>,
        last_seen_tip_hash: Option<block::Hash>,
    ) {
        match e {
            // Rejecting a transaction already in state would speed up further
            // download attempts without checking the state. However it would
            // make the reject list grow forever.
            //
            // TODO: revisit after reviewing the rejected list cleanup criteria?
            // TODO: if we decide to reject it, then we need to pass the block hash
            // to State::Confirmed. This would require the zs::Response::Transaction
            // to include the hash, which would need to be implemented.
            TransactionDownloadVerifyError::InState |
            // An unknown error in the state service, better do nothing
            TransactionDownloadVerifyError::StateError(_) |
            // If download failed, do nothing; the crawler will end up trying to
            // download it again.
            TransactionDownloadVerifyError::DownloadFailed(_) |
            // If it was cancelled then a block was mined, or there was a network
            // upgrade, etc. No reason to reject it.
            TransactionDownloadVerifyError::Cancelled => {}

            // Consensus verification failed. Reject transaction for the current tip only if the
            // tip did not advance while the verification task was in flight.
            TransactionDownloadVerifyError::Invalid {
                error,
                expected_tip,
                enqueued_tip_hash,
                spent_outpoints,
                ..
            } => {
                let verified_at_current_tip = expected_tip == current_tip
                    && match (expected_tip, last_seen_tip_hash) {
                        (Some((_, tip_hash)), Some(seen_hash)) => tip_hash == seen_hash,
                        _ => true,
                    }
                    && match (enqueued_tip_hash, last_seen_tip_hash) {
                        (Some(enqueued_hash), Some(seen_hash)) => enqueued_hash == seen_hash,
                        _ => true,
                    };
                if !verified_at_current_tip {
                    tracing::debug!(
                        ?tx_id,
                        ?expected_tip,
                        ?enqueued_tip_hash,
                        ?current_tip,
                        ?last_seen_tip_hash,
                        "skipping tip rejection for transaction verified against a stale chain tip",
                    );
                    return;
                }

                // If every input spent by `tx_id` currently exists as an unspent output created by
                // the latest tip block or by a resident mempool transaction, `TransparentInputNotFound`
                // came from an in-flight read racing parent commit, so do not poison the child.
                if matches!(
                    error,
                    zebra_consensus::error::TransactionError::TransparentInputNotFound
                ) && !spent_outpoints.is_empty()
                    && spent_outpoints.iter().all(|outpoint| {
                        self.tip_mined_unspent_outpoints.contains(outpoint)
                            || self.created_output(outpoint).is_some()
                    })
                {
                    tracing::debug!(
                        ?tx_id,
                        "skipping tip rejection for TransparentInputNotFound whose inputs are now available",
                    );
                    return;
                }

                self.reject(tx_id, ExactTipRejectionError::FailedVerification(error).into())
            }

            // Rejected as non-standard before verification, cached like the storage-time check.
            TransactionDownloadVerifyError::NonStandard(error) => self.reject(tx_id, error.into()),
        }
    }

    /// Remove transactions from the mempool if they have not been mined after a
    /// specified height, per [ZIP-203].
    ///
    /// > Transactions will have a new field, nExpiryHeight, which will set the
    /// > block height after which transactions will be removed from the mempool
    /// > if they have not been mined.
    ///
    ///
    /// [ZIP-203]: https://zips.z.cash/zip-0203#specification
    pub fn remove_expired_transactions(
        &mut self,
        tip_height: zebra_chain::block::Height,
    ) -> HashSet<UnminedTxId> {
        let mut expired_ids = HashSet::new();

        for (&tx_id, tx) in self.transactions() {
            if let Some(expiry_height) = tx.transaction.transaction.expiry_height() {
                if tip_height >= expiry_height {
                    expired_ids.insert(tx_id);
                }
            }
        }

        // expiry height is effecting data, so we match by non-malleable TXID
        let removed_tx_ids = self
            .verified
            .remove_all_that(|tx| expired_ids.contains(&tx.transaction.id.mined_id()));

        // Reject directly expired transactions across the chain, and reject any transitively
        // removed dependents for the current tip so pending output waiters wake immediately.
        for &removed_id in &removed_tx_ids {
            let reason = if expired_ids.contains(&removed_id.mined_id()) {
                SameEffectsChainRejectionError::Expired.into()
            } else {
                SameEffectsTipRejectionError::MissingOutput.into()
            };
            self.reject(removed_id, reason);
        }

        removed_tx_ids
    }

    /// Check if transaction should be downloaded and/or verified.
    ///
    /// If it is already in the mempool (or in its rejected list)
    /// then it shouldn't be downloaded/verified.
    pub fn should_download_or_verify(&mut self, txid: UnminedTxId) -> Result<(), MempoolError> {
        // Check if the transaction is already in the mempool.
        if self.contains_transaction_exact(&txid.mined_id()) {
            return Err(MempoolError::InMempool);
        }
        if let Some(error) = self.rejection_error(&txid) {
            return Err(error);
        }
        Ok(())
    }

    /// Update metrics related to the rejected lists.
    ///
    /// Must be called every time the rejected lists change.
    fn update_rejected_metrics(&mut self) {
        let rejected_count = self.rejected_transaction_count();
        metrics::gauge!("mempool.rejected.transaction.ids",).set(rejected_count as f64);
        // This is just an approximation.
        // TODO: make it more accurate #2869
        let item_size = size_of::<(transaction::Hash, SameEffectsTipRejectionError)>();
        metrics::gauge!("mempool.rejected.transaction.ids.bytes",)
            .set((rejected_count * item_size) as f64);
    }
}
