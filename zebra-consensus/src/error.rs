//! Errors that can occur when checking consensus rules.
//!
//! Each error variant corresponds to a consensus rule, so enumerating
//! all possible verification failures enumerates the consensus rules we
//! implement, and ensures that we don't reject blocks or transactions
//! for a non-enumerated reason.

use std::{array::TryFromSliceError, convert::Infallible};

use chrono::{DateTime, Utc};
use thiserror::Error;

use zcash_protocol::value::BalanceError;
use zebra_chain::{
    amount, block, ironwood, orchard,
    parameters::subsidy::SubsidyError,
    sapling,
    shielded_pool::ShieldedPool,
    sprout,
    transparent::{self, MIN_TRANSPARENT_COINBASE_MATURITY},
};
use zebra_state::ValidateContextError;

use crate::{
    block::MAX_BLOCK_SIGOPS,
    transaction::check::{
        MAX_STANDARD_SCRIPTSIG_SIZE, MAX_STANDARD_TX_SIGOPS, MAX_STANDARD_TX_SIZE,
    },
    BoxError,
};

#[cfg(any(test, feature = "proptest-impl"))]
use proptest_derive::Arbitrary;

#[cfg(test)]
mod tests;

/// Workaround for format string identifier rules.
const MAX_EXPIRY_HEIGHT: block::Height = block::Height::MAX_EXPIRY_HEIGHT;

/// Errors for semantic transaction validation.
#[derive(Error, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(any(test, feature = "proptest-impl"), derive(Arbitrary))]
#[allow(missing_docs)]
pub enum TransactionError {
    #[error("first transaction must be coinbase")]
    CoinbasePosition,

    #[error("coinbase input found in non-coinbase transaction")]
    CoinbaseAfterFirst,

    #[error("coinbase transaction MUST NOT have any JoinSplit descriptions")]
    CoinbaseHasJoinSplit,

    #[error("coinbase transaction MUST NOT have any Spend descriptions")]
    CoinbaseHasSpend,

    #[error("coinbase transaction MUST NOT have any Output descriptions pre-Heartwood")]
    CoinbaseHasOutputPreHeartwood,

    #[error("coinbase transaction MUST NOT have the EnableSpendsOrchard flag set")]
    CoinbaseHasEnableSpendsOrchard,

    #[error("coinbase transaction MUST NOT have the EnableSpendsIronwood flag set")]
    CoinbaseHasEnableSpendsIronwood,

    #[error("coinbase transaction MUST have an empty Orchard component (no Orchard actions) from NU6.3 onward")]
    CoinbaseHasOrchardActions,

    #[error("coinbase transaction MUST NOT have any Sapling outputs from NU8 onward")]
    CoinbaseHasSaplingOutputs,

    #[error("Orchard transaction MUST NOT have the EnableCrossAddress flag set")]
    OrchardHasEnableCrossAddress,

    #[error("coinbase transaction Sapling or Orchard outputs MUST be decryptable with an all-zero outgoing viewing key")]
    CoinbaseOutputsNotDecryptable,

    #[error("coinbase inputs MUST NOT exist in mempool")]
    CoinbaseInMempool,

    #[error("non-coinbase transactions MUST NOT have coinbase inputs")]
    NonCoinbaseHasCoinbaseInput,

    #[error("the tx is not coinbase, but it should be")]
    NotCoinbase,

    #[error("transaction is locked until after block height {}", _0.0)]
    LockedUntilAfterBlockHeight(block::Height),

    #[error("transaction is locked until after block time {0}")]
    #[cfg_attr(any(test, feature = "proptest-impl"), proptest(skip))]
    LockedUntilAfterBlockTime(DateTime<Utc>),

    #[error(
        "coinbase expiry {expiry_height:?} must be the same as the block {block_height:?} \
         after NU5 activation, failing transaction: {transaction_hash:?}"
    )]
    CoinbaseExpiryBlockHeight {
        expiry_height: Option<zebra_chain::block::Height>,
        block_height: zebra_chain::block::Height,
        transaction_hash: zebra_chain::transaction::Hash,
    },

    #[error("could not construct coinbase tx: {0}")]
    CoinbaseConstruction(String),

    #[error(
        "expiry {expiry_height:?} must be less than the maximum {MAX_EXPIRY_HEIGHT:?} \
         coinbase: {is_coinbase}, block: {block_height:?}, failing transaction: {transaction_hash:?}"
    )]
    MaximumExpiryHeight {
        expiry_height: zebra_chain::block::Height,
        is_coinbase: bool,
        block_height: zebra_chain::block::Height,
        transaction_hash: zebra_chain::transaction::Hash,
    },

    #[error(
        "transaction must not be mined at a block {block_height:?} \
         greater than its expiry {expiry_height:?}, failing transaction {transaction_hash:?}"
    )]
    ExpiredTransaction {
        expiry_height: zebra_chain::block::Height,
        block_height: zebra_chain::block::Height,
        transaction_hash: zebra_chain::transaction::Hash,
    },

    #[error("coinbase transaction failed subsidy validation: {0}")]
    #[cfg_attr(any(test, feature = "proptest-impl"), proptest(skip))]
    Subsidy(#[from] SubsidyError),

    #[error("transaction version number MUST be >= 4")]
    WrongVersion,

    #[error("transaction version {0} not supported by the network upgrade {1:?}")]
    UnsupportedByNetworkUpgrade(u32, zebra_chain::parameters::NetworkUpgrade),

    #[error("must have at least one input: transparent, shielded spend, or joinsplit")]
    NoInputs,

    #[error("must have at least one output: transparent, shielded output, or joinsplit")]
    NoOutputs,

    #[error("if there are no Spends or Outputs, the value balance MUST be 0.")]
    BadBalance,

    #[error("could not verify a transparent script: {0}")]
    #[cfg_attr(any(test, feature = "proptest-impl"), proptest(skip))]
    Script(#[from] zebra_script::Error),

    #[error("spend description cv and rk MUST NOT be of small order")]
    SmallOrder,

    // TODO: the underlying error is bellman::VerificationError, but it does not implement
    // Arbitrary as required here.
    #[error("spend proof MUST be valid given a primary input formed from the other fields except spendAuthSig: {0}")]
    Groth16(String),

    // TODO: the underlying error is io::Error, but it does not implement Clone as required here.
    #[error("Groth16 proof is malformed: {0}")]
    MalformedGroth16(String),

    #[error(
        "Sprout joinSplitSig MUST represent a valid signature under joinSplitPubKey of dataToBeSigned: {0}"
    )]
    #[cfg_attr(any(test, feature = "proptest-impl"), proptest(skip))]
    Ed25519(#[from] zebra_chain::primitives::ed25519::Error),

    #[error("Sapling bindingSig MUST represent a valid signature under the transaction binding validating key bvk of SigHash: {0}")]
    #[cfg_attr(any(test, feature = "proptest-impl"), proptest(skip))]
    RedJubjub(zebra_chain::primitives::redjubjub::Error),

    #[error("Orchard bindingSig MUST represent a valid signature under the transaction binding validating key bvk of SigHash: {0}")]
    #[cfg_attr(any(test, feature = "proptest-impl"), proptest(skip))]
    RedPallas(zebra_chain::primitives::reddsa::Error),

    #[error("Sapling proof or signature verification failed")]
    SaplingVerificationFailed,

    #[error("Orchard or Ironwood Halo2 proof verification failed")]
    Halo2VerificationFailed,

    #[error("could not convert an asynchronous verification error: {0}")]
    InternalDowncastError(String),

    #[error("either vpub_old or vpub_new must be zero")]
    BothVPubsNonZero,

    #[error("adding to the sprout pool is disabled after Canopy")]
    DisabledAddToSproutPool,

    #[error("the Orchard value balance must be non-negative from NU6.3 onward")]
    NegativeOrchardValueBalance,

    #[error("the Sapling value balance must be non-negative from NU8 onward")]
    NegativeSaplingValueBalance,

    #[error("could not calculate the transaction fee")]
    IncorrectFee,

    #[error("transparent double-spend: {_0:?} is spent twice")]
    DuplicateTransparentSpend(transparent::OutPoint),

    #[error("sprout double-spend: duplicate nullifier: {_0:?}")]
    DuplicateSproutNullifier(sprout::Nullifier),

    #[error("sapling double-spend: duplicate nullifier: {_0:?}")]
    DuplicateSaplingNullifier(sapling::Nullifier),

    #[error("orchard double-spend: duplicate nullifier: {_0:?}")]
    DuplicateOrchardNullifier(orchard::Nullifier),

    #[error("ironwood double-spend: duplicate nullifier: {_0:?}")]
    DuplicateIronwoodNullifier(ironwood::Nullifier),

    #[error("must have at least one active orchard flag")]
    NotEnoughOrchardFlags,

    #[error("must have at least one active ironwood flag")]
    NotEnoughIronwoodFlags,

    #[error("could not find transparent input UTXO in the best chain or mempool")]
    TransparentInputNotFound,

    #[error("could not contextually validate transaction on best chain: {0}")]
    #[cfg_attr(any(test, feature = "proptest-impl"), proptest(skip))]
    // This error variant is at least 128 bytes
    ValidateContextError(Box<ValidateContextError>),

    #[error("could not validate mempool transaction lock time on best chain: {0}")]
    #[cfg_attr(any(test, feature = "proptest-impl"), proptest(skip))]
    // TODO: turn this into a typed error
    ValidateMempoolLockTimeError(String),

    #[error(
        "immature transparent coinbase spend: \
        attempt to spend {outpoint:?} at {spend_height:?}, \
        but spends are invalid before {min_spend_height:?}, \
        which is {MIN_TRANSPARENT_COINBASE_MATURITY:?} blocks \
        after it was created at {created_height:?}"
    )]
    #[non_exhaustive]
    ImmatureTransparentCoinbaseSpend {
        outpoint: transparent::OutPoint,
        spend_height: block::Height,
        min_spend_height: block::Height,
        created_height: block::Height,
    },

    #[error(
        "unshielded transparent coinbase spend: {outpoint:?} \
         must be spent in a transaction which only has shielded outputs"
    )]
    #[non_exhaustive]
    UnshieldedTransparentCoinbaseSpend {
        outpoint: transparent::OutPoint,
        min_spend_height: block::Height,
    },

    #[error(
        "failed to verify ZIP-317 transaction rules, transaction was not inserted to mempool: {0}"
    )]
    #[cfg_attr(any(test, feature = "proptest-impl"), proptest(skip))]
    Zip317(#[from] zebra_chain::transaction::zip317::Error),

    // Mempool admission policy: this transaction cannot fit in the next block's ZIP 218 budget.
    // Block consensus checks the aggregate budget and uses BlockError::TooManyShieldedActions.
    #[error(
        "mempool transaction has {count} {pool}, exceeding the next block's ZIP 218 limit of {limit}"
    )]
    #[cfg_attr(any(test, feature = "proptest-impl"), proptest(skip))]
    TooManyShieldedActions {
        pool: &'static str,
        count: usize,
        limit: usize,
    },

    // Mempool standardness (policy) rejections, applied before script verification.
    // These are not consensus rules: the same input scripts are valid in blocks.
    #[error(
        "mempool transaction input {input_index} has a {size} byte scriptSig, \
         above the {MAX_STANDARD_SCRIPTSIG_SIZE} byte standardness limit"
    )]
    NonStandardScriptSigSize { input_index: usize, size: usize },

    #[error("mempool transaction input {input_index} has a non-push-only scriptSig")]
    NonStandardScriptSigNotPushOnly { input_index: usize },

    #[error("mempool transaction has non-standard transparent inputs")]
    NonStandardInputs,

    /// A mempool transaction exceeds the total legacy and P2SH sigop standardness limit.
    #[error(
        "mempool transaction has {sigops} signature operations, \
         above the {MAX_STANDARD_TX_SIGOPS} standardness limit"
    )]
    NonStandardSigops {
        /// The transaction's total number of legacy and P2SH signature operations.
        sigops: u32,
    },

    /// A mempool transaction exceeds the standard serialized transaction size limit ([ZIP 273]).
    ///
    /// [ZIP 273]: https://zips.z.cash/zip-0273#relay-policy
    #[error(
        "mempool transaction is {size} bytes, \
         above the {MAX_STANDARD_TX_SIZE} byte standardness limit"
    )]
    NonStandardTransactionSize {
        /// The transaction's serialized size in bytes.
        size: usize,
    },

    /// A legacy transparent input spends a post-quantum (PQ) coin.
    ///
    /// A legacy input spends only a legacy coin, and a PQ input spends only a PQ coin. The txid
    /// of the transaction that created a coin fixes the coin's kind, so the mismatch never
    /// depends on the chain tip.
    #[error("legacy transparent input {input_index} spends a post-quantum coin")]
    LegacyInputSpendsPqCoin {
        /// The index of the input among the legacy inputs.
        input_index: usize,
    },

    /// A post-quantum (PQ) transparent input spends a legacy coin.
    ///
    /// See [`TransactionError::LegacyInputSpendsPqCoin`].
    #[error("post-quantum transparent input {pq_input_index} spends a legacy coin")]
    PqInputSpendsLegacyCoin {
        /// The index of the input among the PQ inputs.
        pq_input_index: usize,
    },

    #[error("transaction uses an incorrect consensus branch id")]
    WrongConsensusBranchId,

    #[error("wrong tx format: tx version is ≥ 5, but `nConsensusBranchId` is missing")]
    MissingConsensusBranchId,

    #[error("input/output error")]
    Io(String),

    #[error("failed to convert a slice")]
    TryFromSlice(String),

    #[error("invalid amount")]
    Amount(String),

    #[error("invalid balance")]
    Balance(String),

    #[error("Orchard proof has a non-canonical size")]
    OrchardProofSize,

    #[error("Ironwood proof has a non-canonical size")]
    IronwoodProofSize,

    /// A V7 transaction breaks one of the ZIP 248 rules that `zcash_primitives` checks.
    /// Holds that library's message.
    #[error("V7 transaction breaks a ZIP 248 consensus rule: {0}")]
    V7ConsensusRule(String),

    #[error(
        "V7 transaction's transparent value pool delta MUST be the total value of its \
         transparent inputs minus the total value of its transparent outputs"
    )]
    SpentValueDeltaMismatch,

    /// A V7 transaction's ZIP 233 NSM value pool delta is positive, which would mint value.
    #[error("V7 transaction's ZIP 233 NSM value pool delta MUST NOT add value")]
    V7NsmAddsValue,

    /// A transaction has a component in a shielded pool that is frozen at its height.
    ///
    /// Nodes that haven't adopted the freeze still relay such transactions and blocks, so this
    /// error doesn't make a peer misbehave.
    #[error("transaction has {pool} components, but the {pool} pool is frozen from height {}", freeze_height.0)]
    FrozenShieldedPool {
        /// The frozen pool that the transaction has a component in.
        pool: ShieldedPool,
        /// The first height at which the pool is frozen.
        freeze_height: block::Height,
    },

    #[error("unexpected error")]
    Other(String),
}

impl From<ValidateContextError> for TransactionError {
    fn from(err: ValidateContextError) -> Self {
        TransactionError::ValidateContextError(Box::new(err))
    }
}

impl From<zcash_transparent::builder::Error> for TransactionError {
    fn from(err: zcash_transparent::builder::Error) -> Self {
        TransactionError::CoinbaseConstruction(err.to_string())
    }
}

impl From<zcash_primitives::transaction::builder::Error<Infallible>> for TransactionError {
    fn from(err: zcash_primitives::transaction::builder::Error<Infallible>) -> Self {
        TransactionError::CoinbaseConstruction(err.to_string())
    }
}

impl From<BalanceError> for TransactionError {
    fn from(err: BalanceError) -> Self {
        TransactionError::Balance(err.to_string())
    }
}

impl From<std::io::Error> for TransactionError {
    fn from(err: std::io::Error) -> Self {
        TransactionError::Io(err.to_string())
    }
}

impl From<TryFromSliceError> for TransactionError {
    fn from(err: TryFromSliceError) -> Self {
        TransactionError::TryFromSlice(err.to_string())
    }
}

impl From<amount::Error> for TransactionError {
    fn from(err: amount::Error) -> Self {
        TransactionError::Amount(err.to_string())
    }
}

// TODO: use a dedicated variant and From impl for each concrete type, and update callers (#5732)
impl From<BoxError> for TransactionError {
    fn from(mut err: BoxError) -> Self {
        // Preserve the concrete shielded proof/signature verification error types so they keep
        // their mempool misbehaviour score. Without these downcasts a failed Orchard/Ironwood
        // Halo2 proof, Orchard binding signature, or Sprout JoinSplit signature would collapse to
        // `InternalDowncastError` (score 0), letting a peer force verification without being banned.
        // See <https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-2p4c-3q4q-p463>.
        //
        // Transparent script failures need the same treatment, see
        // <https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-jq45-ghw5-v37x>.
        match err.downcast::<zebra_script::Error>() {
            Ok(e) => return TransactionError::Script(*e),
            Err(e) => err = e,
        }

        match err.downcast::<zebra_chain::primitives::ed25519::Error>() {
            Ok(e) => return TransactionError::Ed25519(*e),
            Err(e) => err = e,
        }

        match err.downcast::<zebra_chain::primitives::redjubjub::Error>() {
            Ok(e) => return TransactionError::RedJubjub(*e),
            Err(e) => err = e,
        }

        match err.downcast::<zebra_chain::primitives::reddsa::Error>() {
            Ok(e) => return TransactionError::RedPallas(*e),
            Err(e) => err = e,
        }

        match err.downcast::<ValidateContextError>() {
            Ok(e) => return (*e).into(),
            Err(e) => err = e,
        }

        // buffered transaction verifier service error
        match err.downcast::<TransactionError>() {
            Ok(e) => return *e,
            Err(e) => err = e,
        }

        TransactionError::InternalDowncastError(format!(
            "downcast to known transaction error type failed, original error: {err:?}",
        ))
    }
}

impl TransactionError {
    /// Returns `true` if a block with this transaction can't be accepted, whoever sends it.
    ///
    /// See [`VerifyBlockError::rejects_block()`](crate::VerifyBlockError::rejects_block). A new
    /// kind of error must be added here, so there is no wildcard.
    pub fn rejects_block(&self) -> bool {
        use TransactionError::*;

        match self {
            CoinbasePosition
            | CoinbaseAfterFirst
            | CoinbaseHasJoinSplit
            | CoinbaseHasSpend
            | CoinbaseHasOutputPreHeartwood
            | CoinbaseHasEnableSpendsOrchard
            | CoinbaseHasEnableSpendsIronwood
            | CoinbaseHasOrchardActions
            | CoinbaseHasSaplingOutputs
            | OrchardHasEnableCrossAddress
            | CoinbaseOutputsNotDecryptable
            | NonCoinbaseHasCoinbaseInput
            | NotCoinbase
            | LockedUntilAfterBlockHeight(_)
            | LockedUntilAfterBlockTime(_)
            | MaximumExpiryHeight { .. }
            | ExpiredTransaction { .. }
            | Subsidy(_)
            | WrongVersion
            | UnsupportedByNetworkUpgrade(..)
            | NoInputs
            | NoOutputs
            | BadBalance
            | Script(_)
            | SmallOrder
            | Groth16(_)
            | MalformedGroth16(_)
            | Ed25519(_)
            | RedJubjub(_)
            | RedPallas(_)
            | SaplingVerificationFailed
            | Halo2VerificationFailed
            | BothVPubsNonZero
            | DisabledAddToSproutPool
            | NegativeOrchardValueBalance
            | NegativeSaplingValueBalance
            | IncorrectFee
            | DuplicateTransparentSpend(_)
            | DuplicateSproutNullifier(_)
            | DuplicateSaplingNullifier(_)
            | DuplicateOrchardNullifier(_)
            | DuplicateIronwoodNullifier(_)
            | NotEnoughOrchardFlags
            | NotEnoughIronwoodFlags
            | ImmatureTransparentCoinbaseSpend { .. }
            | UnshieldedTransparentCoinbaseSpend { .. }
            | LegacyInputSpendsPqCoin { .. }
            | PqInputSpendsLegacyCoin { .. }
            | WrongConsensusBranchId
            | MissingConsensusBranchId
            | Amount(_)
            | Balance(_)
            | OrchardProofSize
            | IronwoodProofSize
            | V7ConsensusRule(_)
            | SpentValueDeltaMismatch
            | V7NsmAddsValue
            // This node has adopted the freeze, whatever the node that sent the block does.
            | FrozenShieldedPool { .. } => true,

            ValidateContextError(err) => err.rejects_block(),

            // The body isn't the one that the header commits to.
            CoinbaseExpiryBlockHeight { .. }
            // The lookup gives up after some time, and the output can still arrive. A block that
            // spends an output that never existed gets the same error, and the two can't be
            // told apart here. A wrong "yes" would make a syncer leave a valid chain, so such a
            // block is only left when another branch has more work.
            | TransparentInputNotFound
            // Nothing is known about the transaction.
            | InternalDowncastError(_)
            | Io(_)
            | TryFromSlice(_)
            | Other(_)
            // Only for building a block.
            | CoinbaseConstruction(_)
            // Only for the mempool. The same transactions are valid in blocks.
            | CoinbaseInMempool
            | ValidateMempoolLockTimeError(_)
            | Zip317(_)
            | TooManyShieldedActions { .. }
            | NonStandardScriptSigSize { .. }
            | NonStandardScriptSigNotPushOnly { .. }
            | NonStandardInputs
            | NonStandardSigops { .. }
            | NonStandardTransactionSize { .. } => false,
        }
    }

    /// Returns a suggested misbehaviour score increment for a certain error when
    /// verifying a mempool transaction.
    pub fn mempool_misbehavior_score(&self) -> u32 {
        use TransactionError::*;

        // TODO: Adjust these values based on zcashd (#9258).
        match self {
            ImmatureTransparentCoinbaseSpend { .. }
            | UnshieldedTransparentCoinbaseSpend { .. }
            | CoinbasePosition
            | CoinbaseAfterFirst
            | CoinbaseHasJoinSplit
            | CoinbaseHasSpend
            | CoinbaseHasOutputPreHeartwood
            | CoinbaseHasEnableSpendsOrchard
            | CoinbaseHasEnableSpendsIronwood
            | CoinbaseHasOrchardActions
            | CoinbaseHasSaplingOutputs
            | OrchardHasEnableCrossAddress
            | CoinbaseOutputsNotDecryptable
            | CoinbaseInMempool
            | NonCoinbaseHasCoinbaseInput
            | CoinbaseExpiryBlockHeight { .. }
            | MaximumExpiryHeight { .. }
            | IncorrectFee
            | DuplicateTransparentSpend(_)
            | DuplicateSproutNullifier(_)
            | DuplicateSaplingNullifier(_)
            | DuplicateOrchardNullifier(_)
            | DuplicateIronwoodNullifier(_)
            | Subsidy(_)
            | WrongVersion
            | NoInputs
            | NoOutputs
            | BadBalance
            | Script(_)
            | SmallOrder
            | Groth16(_)
            | MalformedGroth16(_)
            | Ed25519(_)
            | RedJubjub(_)
            | RedPallas(_)
            | SaplingVerificationFailed
            | Halo2VerificationFailed
            | OrchardProofSize
            | IronwoodProofSize
            | BothVPubsNonZero
            | DisabledAddToSproutPool
            | NegativeOrchardValueBalance
            | NegativeSaplingValueBalance
            | NotEnoughOrchardFlags
            | NotEnoughIronwoodFlags
            | WrongConsensusBranchId
            | MissingConsensusBranchId
            | LockedUntilAfterBlockHeight(_)
            | LockedUntilAfterBlockTime(_)
            | V7ConsensusRule(_)
            | V7NsmAddsValue
            | SpentValueDeltaMismatch
            | LegacyInputSpendsPqCoin { .. }
            | PqInputSpendsLegacyCoin { .. } => 100,

            // Nodes that haven't adopted a shielded pool freeze relay transactions and blocks
            // that break it honestly, so a peer that sends one isn't misbehaving.
            FrozenShieldedPool { .. } => 0,

            // Standardness (policy) rejections must not be punished: non-standard
            // transactions are consensus-valid, and zcashd relays a reject message
            // without a DoS score for them.
            _other => 0,
        }
    }
}

#[derive(Error, Clone, Debug, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum BlockError {
    #[error("block contains invalid transactions")]
    Transaction(#[from] TransactionError),

    #[error("block has no transactions")]
    NoTransactions,

    #[error("block has mismatched merkle root")]
    BadMerkleRoot {
        actual: zebra_chain::block::merkle::Root,
        expected: zebra_chain::block::merkle::Root,
    },

    #[error("block contains duplicate transactions")]
    DuplicateTransaction,

    #[error("block {0:?} is already in present in the state {1:?}")]
    AlreadyInChain(zebra_chain::block::Hash, zebra_state::KnownBlock),

    #[error("invalid block {0:?}: missing block height")]
    MissingHeight(zebra_chain::block::Hash),

    #[error("invalid block height {0:?} in {1:?}: greater than the maximum height {2:?}")]
    MaxHeight(
        zebra_chain::block::Height,
        zebra_chain::block::Hash,
        zebra_chain::block::Height,
    ),

    #[error("invalid difficulty threshold in block header {0:?} {1:?}")]
    InvalidDifficulty(zebra_chain::block::Height, zebra_chain::block::Hash),

    #[error("block {0:?} has a difficulty threshold {2:?} that is easier than the {3:?} difficulty limit {4:?}, hash: {1:?}")]
    TargetDifficultyLimit(
        zebra_chain::block::Height,
        zebra_chain::block::Hash,
        zebra_chain::work::difficulty::ExpandedDifficulty,
        zebra_chain::parameters::Network,
        zebra_chain::work::difficulty::ExpandedDifficulty,
    ),

    #[error(
        "block {0:?} on {3:?} has a hash {1:?} that is easier than its difficulty threshold {2:?}"
    )]
    DifficultyFilter(
        zebra_chain::block::Height,
        zebra_chain::block::Hash,
        zebra_chain::work::difficulty::ExpandedDifficulty,
        zebra_chain::parameters::Network,
    ),

    #[error("transaction has wrong consensus branch id for block network upgrade")]
    WrongTransactionConsensusBranchId,

    #[error("block {height:?} {hash:?} has {count} {pool}, but the limit is {limit}")]
    TooManyShieldedActions {
        height: zebra_chain::block::Height,
        hash: zebra_chain::block::Hash,
        pool: &'static str,
        count: usize,
        limit: usize,
    },

    #[error(
        "block {height:?} {hash:?} has {sigops} legacy transparent signature operations, \
         but the limit is {MAX_BLOCK_SIGOPS}"
    )]
    TooManyTransparentSignatureOperations {
        height: zebra_chain::block::Height,
        hash: zebra_chain::block::Hash,
        sigops: u32,
    },

    #[error("summing miner fees for block {height:?} {hash:?} failed: {source:?}")]
    SummingMinerFees {
        height: zebra_chain::block::Height,
        hash: zebra_chain::block::Hash,
        source: amount::Error,
    },

    #[error("unexpected error occurred: {0}")]
    Other(String),
}

impl From<SubsidyError> for BlockError {
    fn from(err: SubsidyError) -> BlockError {
        BlockError::Transaction(TransactionError::Subsidy(err))
    }
}

impl From<amount::Error> for BlockError {
    fn from(e: amount::Error) -> Self {
        Self::from(SubsidyError::from(e))
    }
}

impl BlockError {
    /// Returns `true` if this is definitely a duplicate request.
    /// Some duplicate requests might not be detected, and therefore return `false`.
    pub fn is_duplicate_request(&self) -> bool {
        matches!(self, BlockError::AlreadyInChain(..))
    }

    /// Returns `true` if the block can't be accepted, whoever sends it.
    ///
    /// See [`VerifyBlockError::rejects_block()`](crate::VerifyBlockError::rejects_block). A new
    /// kind of error must be added here, so there is no wildcard.
    pub fn rejects_block(&self) -> bool {
        use BlockError::*;

        match self {
            Transaction(err) => err.rejects_block(),
            MissingHeight(_)
            | MaxHeight(..)
            | InvalidDifficulty(..)
            | TargetDifficultyLimit(..)
            | DifficultyFilter(..)
            | WrongTransactionConsensusBranchId
            | TooManyShieldedActions { .. }
            | TooManyTransparentSignatureOperations { .. }
            | SummingMinerFees { .. } => true,

            // The body isn't the one that the header commits to.
            NoTransactions
            | BadMerkleRoot { .. }
            | DuplicateTransaction
            | AlreadyInChain(..)
            | Other(_) => false,
        }
    }

    /// Returns a suggested misbehaviour score increment for a certain error.
    pub(crate) fn misbehavior_score(&self) -> u32 {
        use BlockError::*;

        match self {
            MissingHeight(_)
            | MaxHeight(_, _, _)
            | InvalidDifficulty(_, _)
            | TargetDifficultyLimit(_, _, _, _, _)
            | DifficultyFilter(_, _, _, _)
            | NoTransactions
            | BadMerkleRoot { .. }
            | WrongTransactionConsensusBranchId
            | TooManyTransparentSignatureOperations { .. }
            | SummingMinerFees { .. }
            // A block over a ZIP 218 shielded action limit is unambiguously invalid from its own
            // contents, so an honest peer never relays one.
            | TooManyShieldedActions { .. }
            // A block with duplicate transaction hashes is unambiguously invalid, and honest
            // nodes never produce one: it is the CVE-2012-2459 Merkle-malleability case,
            // checked in `block::check::merkle_root_validity()`.
            | DuplicateTransaction => 100,
            Transaction(TransactionError::UnsupportedByNetworkUpgrade(..)) => 100,
            Transaction(err) => err.mempool_misbehavior_score(),
            _other => 0,
        }
    }
}
