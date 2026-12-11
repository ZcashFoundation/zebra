//! Errors that can occur when interacting with the mempool.
//!
//! Most of the mempool errors are related to manipulating transactions in the
//! mempool.

use std::fmt;

#[cfg(any(test, feature = "proptest-impl"))]
use proptest_derive::Arbitrary;
use zebra_node_services::mempool::NonRetryableError;

use super::storage::{
    ExactTipRejectionError, NonStandardTransactionError, SameEffectsChainRejectionError,
    SameEffectsTipRejectionError,
};

/// Returns when the mempool stops rejecting a transaction with an exact tip rejection.
fn exact_tip_rejection_end(error: &ExactTipRejectionError) -> &'static str {
    match error {
        ExactTipRejectionError::FailedStandard(
            NonStandardTransactionError::RejectedShieldedPool(_),
        ) => "this node restarts",
        _ => "the next chain tip block",
    }
}

/// Mempool errors.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(any(test, feature = "proptest-impl"), derive(Arbitrary))]
pub enum MempoolError {
    /// Transaction rejected based on its authorizing data (scripts, proofs,
    /// signatures). The rejection is valid for the current chain tip, except for a
    /// transaction refused for its shielded pool, which stays rejected.
    ///
    /// See [`ExactTipRejectionError`] for more details.
    ///
    /// Note that the mempool caches this error. See [`super::storage::Storage`]
    /// for more details.
    StorageExactTip(ExactTipRejectionError),

    /// Transaction rejected based on its effects (spends, outputs, transaction
    /// header). The rejection is valid for the current chain tip.
    ///
    /// See [`SameEffectsTipRejectionError`] for more details.
    ///
    /// Note that the mempool caches this error. See [`super::storage::Storage`]
    /// for more details.
    StorageEffectsTip(SameEffectsTipRejectionError),

    /// Transaction rejected based on its effects (spends, outputs, transaction
    /// header). The rejection is valid while the current chain continues to
    /// grow.
    ///
    /// See [`SameEffectsChainRejectionError`] for more details.
    ///
    /// Note that the mempool caches this error. See [`super::storage::Storage`]
    /// for more details.
    StorageEffectsChain(SameEffectsChainRejectionError),

    /// Transaction rejected because the mempool already contains another
    /// transaction with the same hash.
    InMempool,

    /// The transaction hash is already queued, so this request was ignored.
    ///
    /// Another peer has already gossiped the same hash to us, or the mempool crawler has fetched it.
    AlreadyQueued,

    /// The queue is at capacity, so this request was ignored.
    ///
    /// The mempool crawler should discover this transaction later.
    /// If it is mined into a block, it will be downloaded by the syncer, or the inbound block downloader.
    ///
    /// The queue's capacity is [`super::downloads::MAX_INBOUND_CONCURRENCY`].
    FullQueue,

    /// The mempool is not enabled yet.
    ///
    /// Zebra enables the mempool when it is at the chain tip.
    Disabled,

    /// The transaction is non-standard.
    NonStandardTransaction(NonStandardTransactionError),
}

impl fmt::Display for MempoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StorageExactTip(error) => write!(
                f,
                "the transaction will be rejected from the mempool until {}: {error}",
                exact_tip_rejection_end(error),
            ),
            Self::StorageEffectsTip(error) => write!(
                f,
                "any transaction with the same effects will be rejected from the mempool until the next chain tip block: {error}"
            ),
            Self::StorageEffectsChain(error) => write!(
                f,
                "any transaction with the same effects will be rejected from the mempool until a chain reset: {error}"
            ),
            Self::InMempool => f.write_str("transaction already exists in mempool"),
            Self::AlreadyQueued => {
                f.write_str("transaction dropped because it is already queued for download")
            }
            Self::FullQueue => f.write_str("transaction dropped because the queue is full"),
            Self::Disabled => {
                f.write_str("mempool is disabled since synchronization is behind the chain tip")
            }
            Self::NonStandardTransaction(_) => f.write_str("transaction is non-standard"),
        }
    }
}

impl std::error::Error for MempoolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::StorageExactTip(ExactTipRejectionError::FailedVerification(tx_error)) => {
                Some(tx_error)
            }
            Self::StorageExactTip(ExactTipRejectionError::FailedStandard(_))
            | Self::StorageEffectsTip(SameEffectsTipRejectionError::SpendConflict)
            | Self::StorageEffectsChain(_)
            | Self::InMempool
            | Self::NonStandardTransaction(_) => Some(&NonRetryableError),
            Self::StorageEffectsTip(SameEffectsTipRejectionError::MissingOutput)
            | Self::AlreadyQueued
            | Self::FullQueue
            | Self::Disabled => None,
        }
    }
}

impl From<ExactTipRejectionError> for MempoolError {
    fn from(error: ExactTipRejectionError) -> Self {
        Self::StorageExactTip(error)
    }
}

impl From<SameEffectsTipRejectionError> for MempoolError {
    fn from(error: SameEffectsTipRejectionError) -> Self {
        Self::StorageEffectsTip(error)
    }
}

impl From<SameEffectsChainRejectionError> for MempoolError {
    fn from(error: SameEffectsChainRejectionError) -> Self {
        Self::StorageEffectsChain(error)
    }
}

impl From<NonStandardTransactionError> for MempoolError {
    fn from(error: NonStandardTransactionError) -> Self {
        Self::NonStandardTransaction(error)
    }
}
