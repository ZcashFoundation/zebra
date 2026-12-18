//! State [`tower::Service`] response types.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use chrono::{DateTime, Utc};

use zebra_chain::{
    amount::{Amount, NonNegative},
    block::{self, Block, ChainHistoryMmrRootHash, SerializedBlock},
    block_info::BlockInfo,
    orchard, sapling,
    serialization::DateTime32,
    subtree::{NoteCommitmentSubtreeData, NoteCommitmentSubtreeIndex},
    transaction::{self, SerializedTransaction, Transaction},
    transparent,
    value_balance::ValueBalance,
};

use zebra_chain::work::difficulty::CompactDifficulty;

// Allow *only* these unused imports, so that rustdoc link resolution
// will work with inline links.
#[allow(unused_imports)]
use crate::{ReadRequest, Request};

use crate::{
    service::{
        header_write::{HeaderRejected, HeadersCommitted},
        read::{AddressUtxos, PqKeyUtxos},
    },
    ContextuallyVerifiedBlock, NonFinalizedState, TransactionLocation, WatchReceiver,
    MAX_BLOCK_REORG_HEIGHT,
};

#[cfg(test)]
mod tests;

/// Keeps early mining work on a block available while the block is being verified.
///
/// The state withdraws the work when the guard and all its clones are dropped.
#[derive(Clone, Debug)]
pub struct MiningCandidateGuard(pub(crate) tokio::sync::watch::Sender<()>);

impl MiningCandidateGuard {
    /// Returns a guard for tests, and a receiver that closes when the guard and its clones are
    /// dropped.
    #[cfg(any(test, feature = "proptest-impl"))]
    pub fn new_for_tests() -> (Self, tokio::sync::watch::Receiver<()>) {
        let (guard, verification) = tokio::sync::watch::channel(());

        (Self(guard), verification)
    }
}

impl PartialEq for MiningCandidateGuard {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }
}

impl Eq for MiningCandidateGuard {}

/// A subscription to publications and withdrawals of early mining work.
///
/// A default subscription never reports any changes.
#[derive(Clone, Debug)]
pub struct MiningCandidateChanges(
    pub(crate) tokio::sync::watch::Receiver<Option<crate::service::MiningCandidate>>,
);

impl MiningCandidateChanges {
    /// Returns a subscription for tests, and a function that changes what it reports: early
    /// mining work with a parent hash and chain info is published, and `None` withdraws it.
    #[cfg(any(test, feature = "proptest-impl"))]
    pub fn new_for_tests() -> (
        Self,
        impl Fn(Option<(block::Hash, GetBlockTemplateChainInfo)>) + Send + Sync + 'static,
    ) {
        let (sender, receiver) = tokio::sync::watch::channel(None);
        let set = move |candidate: Option<(block::Hash, GetBlockTemplateChainInfo)>| {
            sender.send_replace(candidate.map(|(parent_hash, chain_info)| {
                crate::service::MiningCandidate::new_for_tests(parent_hash, chain_info)
            }));
        };

        (Self(receiver), set)
    }

    /// Marks the changes up to now as seen, so [`Self::changed`] only reports later ones.
    pub fn mark_seen(&mut self) {
        self.0.mark_unchanged();
    }

    /// Waits until early mining work is published or withdrawn.
    ///
    /// Never returns if the state has shut down, so it can be used in a `select!`.
    pub async fn changed(&mut self) {
        if self.0.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// Waits until early mining work is published, ignoring withdrawals.
    ///
    /// Never returns if the state has shut down, so it can be used in a `select!`.
    pub async fn published(&mut self) {
        loop {
            self.changed().await;

            if self.0.borrow_and_update().is_some() {
                return;
            }
        }
    }
}

impl Default for MiningCandidateChanges {
    fn default() -> Self {
        Self(tokio::sync::watch::channel(None).1)
    }
}

impl PartialEq for MiningCandidateChanges {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }
}

impl Eq for MiningCandidateChanges {}

#[derive(Clone, Debug, PartialEq, Eq)]
/// A response to a [`StateService`](crate::service::StateService) [`Request`].
pub enum Response {
    /// Response to [`Request::MiningCandidate`].
    ///
    /// `None` if nothing is subscribed to early mining work, or if the state is already
    /// computing early work on another block.
    MiningCandidate(Option<MiningCandidateGuard>),

    /// Response to [`Request::CommitSemanticallyVerifiedBlock`] and [`Request::CommitCheckpointVerifiedBlock`]
    /// indicating that a block was successfully committed to the state.
    Committed(block::Hash),

    /// Response to [`Request::InvalidateBlock`] indicating that a block was found and
    /// invalidated in the state.
    Invalidated(block::Hash),

    /// Response to [`Request::ReconsiderBlock`] indicating that a previously invalidated
    /// block was reconsidered and re-committed to the non-finalized state. Contains a list
    /// of block hashes that were reconsidered in the state and successfully re-committed.
    Reconsidered(Vec<block::Hash>),

    // Portions copyright (c) 2026 Zakura Contributors, licensed under the MIT license or the
    // Apache License, Version 2.0, at your option.
    // Adapted from zakura-core/zakura#1117 (https://github.com/zakura-core/zakura/pull/1117).
    /// Response to [`Request::PreciousBlock`] with the hash whose preference was processed.
    /// Finalized blocks and known non-tip blocks succeed without changing the state.
    Precious(block::Hash),

    /// Response to [`Request::Depth`] with the depth of the specified block.
    Depth(Option<u32>),

    /// Response to [`Request::Tip`] with the current best chain tip.
    //
    // TODO: remove this request, and replace it with a call to
    //       `LatestChainTip::best_tip_height_and_hash()`
    Tip(Option<(block::Height, block::Hash)>),

    /// Response to [`Request::BlockLocator`] with a block locator object.
    BlockLocator(Vec<block::Hash>),

    /// Response to [`Request::CommitHeaders`] with the header chain after the commit.
    HeadersCommitted(HeadersCommitted),

    /// Response to [`Request::RejectHeader`] with the header chain after the cut.
    HeaderRejected(HeaderRejected),

    /// Response to [`Request::HeaderTip`] with the header chain tip, or `None`
    /// before genesis is committed.
    HeaderTip(Option<(block::Height, block::Hash)>),

    /// Response to [`Request::HeaderLocator`] with a block locator over the
    /// header chain, with the height of each hash.
    HeaderLocator(Vec<(block::Height, block::Hash)>),

    /// Response to [`Request::HeaderChainHashes`] with the height of the first
    /// hash, and consecutive header chain hashes from that height up.
    ///
    /// The list is empty if the known block is the header tip. `None` if no
    /// known block is on the header chain.
    HeaderChainHashes(Option<(block::Height, Vec<block::Hash>)>),

    /// Response to [`Request::Transaction`] with the specified transaction.
    Transaction(Option<Arc<Transaction>>),

    /// Response to [`Request::AnyChainTransaction`] with the specified transaction.
    AnyChainTransaction(Option<AnyTx>),

    /// Response to [`Request::UnspentBestChainUtxo`] with the UTXO
    UnspentBestChainUtxo(Option<transparent::Utxo>),

    /// Response to [`Request::Block`] with the specified block.
    Block(Option<Arc<Block>>),

    /// Response to [`Request::BlockAndSize`] with the specified block and size.
    BlockAndSize(Option<(Arc<Block>, usize)>),

    /// The response to a `BlockHeader` request.
    BlockHeader {
        /// The header of the requested block
        header: Arc<block::Header>,
        /// The hash of the requested block
        hash: block::Hash,
        /// The height of the requested block
        height: block::Height,
        /// The hash of the next block after the requested block
        next_block_hash: Option<block::Hash>,
    },

    /// The response to a `AwaitUtxo` request, from any non-finalized chains, finalized chain,
    /// pending unverified blocks, or blocks received after the request was sent.
    Utxo(transparent::Utxo),

    /// The response to a `FindBlockHashes` request.
    BlockHashes(Vec<block::Hash>),

    /// The response to a `FindBlockHeaders` request.
    BlockHeaders(Vec<block::CountedHeader>),

    /// Response to [`Request::CheckBestChainTipNullifiersAndAnchors`].
    ///
    /// Does not check transparent UTXO inputs
    ValidBestChainTipNullifiersAndAnchors,

    /// Response to [`Request::BestChainNextMedianTimePast`].
    /// Contains the median-time-past for the *next* block on the best chain.
    BestChainNextMedianTimePast(DateTime32),

    /// Response to [`Request::BestChainBlockHash`] with the specified block hash.
    BlockHash(Option<block::Hash>),

    /// Response to [`Request::KnownBlock`].
    KnownBlock(Option<KnownBlock>),

    /// Response to [`Request::CheckBlockProposalValidity`], with the result of validating the
    /// proposal, which [`Request::CommitContextuallyVerifiedBlock`] can commit once it is solved.
    ValidBlockProposal(Box<ContextuallyVerifiedBlock>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// An enum of block stores in the state where a block hash could be found.
pub enum KnownBlock {
    /// Block is in the finalized portion of the best chain.
    Finalized,

    /// Block is in the best chain.
    BestChain,

    /// Block is in a side chain.
    SideChain,

    /// Block is in a block write channel
    WriteChannel,

    /// Block is queued to be validated and committed, or rejected and dropped.
    Queue,
}

impl std::fmt::Display for KnownBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KnownBlock::Finalized => write!(f, "finalized state"),
            KnownBlock::BestChain => write!(f, "best chain"),
            KnownBlock::SideChain => write!(f, "side chain"),
            KnownBlock::WriteChannel => write!(f, "block write channel"),
            KnownBlock::Queue => write!(f, "validation/commit queue"),
        }
    }
}

/// Information about a transaction in any chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnyTx {
    /// A transaction in the best chain.
    Mined(MinedTx),
    /// A transaction in a side chain, and the hash of the block it is in.
    Side((Arc<Transaction>, block::Hash)),
}

impl From<AnyTx> for Arc<Transaction> {
    fn from(any_tx: AnyTx) -> Self {
        match any_tx {
            AnyTx::Mined(mined_tx) => mined_tx.tx,
            AnyTx::Side((tx, _)) => tx,
        }
    }
}

/// Information about a transaction in the best chain
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MinedTx {
    /// The transaction.
    pub tx: Arc<Transaction>,

    /// The transaction height.
    pub height: block::Height,

    /// The number of confirmations for this transaction
    /// (1 + depth of block the transaction was found in)
    pub confirmations: u32,

    /// The time of the block where the transaction was mined.
    pub block_time: DateTime<Utc>,

    /// The best-chain tip hash captured in the same state snapshot used to
    /// compute `confirmations`.
    ///
    /// Callers that combine this response with other state queries should
    /// pin those follow-up queries to this hash (or to the resolved block
    /// hash for the transaction) rather than issuing a separate `Tip` /
    /// `BestChainBlockHash` request, which would re-sample the chain and
    /// can race with reorgs or new blocks. See issue #10550.
    pub best_chain_tip_hash: block::Hash,
}

impl MinedTx {
    /// Creates a new [`MinedTx`]
    pub fn new(
        tx: Arc<Transaction>,
        height: block::Height,
        confirmations: u32,
        block_time: DateTime<Utc>,
        best_chain_tip_hash: block::Hash,
    ) -> Self {
        Self {
            tx,
            height,
            confirmations,
            block_time,
            best_chain_tip_hash,
        }
    }
}

/// How many non-finalized block references to buffer in [`NonFinalizedBlocksListener`] before blocking sends.
///
/// # Correctness
///
/// This should be large enough to typically avoid blocking the sender when the non-finalized state is full so
/// that the [`NonFinalizedBlocksListener`] reliably receives updates whenever the non-finalized state changes.
///
/// If the buffer does fill, sends apply backpressure (the sender awaits a free slot) rather than
/// dropping blocks, so the listener still receives every block once the consumer catches up.
// `MAX_BLOCK_REORG_HEIGHT` is a small `u32` constant (the reorg limit), so widening it to `usize`
// and doubling it cannot overflow on any supported platform.
const NON_FINALIZED_STATE_CHANGE_BUFFER_SIZE: usize = 2 * MAX_BLOCK_REORG_HEIGHT as usize;

/// A listener for changes in the non-finalized state.
#[derive(Clone, Debug)]
pub struct NonFinalizedBlocksListener(
    pub Arc<tokio::sync::mpsc::Receiver<(zebra_chain::block::Hash, Arc<zebra_chain::block::Block>)>>,
);

impl NonFinalizedBlocksListener {
    /// Sends the blocks in `non_finalized_state` that satisfy `take_cond` to `sender`, in
    /// ascending height order.
    ///
    /// Walks each chain from its tip downwards, taking blocks while `take_cond` holds and stopping
    /// at the first block that fails it, so it sends the blocks a listener hasn't been sent yet by
    /// stopping at the first block it already has.
    ///
    /// Blocks below a fork point belong to every chain that forked there, so each block is only
    /// sent once, as part of the highest-work chain that contains it.
    ///
    /// Returns an error if the receiver has been dropped.
    async fn take_and_send_blocks<'a>(
        sender: &tokio::sync::mpsc::Sender<(block::Hash, Arc<Block>)>,
        non_finalized_state: &'a NonFinalizedState,
        take_cond: impl Fn(&&ContextuallyVerifiedBlock) -> bool + Copy + 'a,
    ) -> Result<(), tokio::sync::mpsc::error::SendError<(block::Hash, Arc<Block>)>> {
        let new_blocks = non_finalized_state.chain_iter().flat_map(move |chain| {
            // Take blocks from the chain in reverse height order until we reach a block the
            // listener already has, then restore ascending height order.
            let mut blocks: Vec<_> = chain
                .blocks
                .values()
                .map(Arc::as_ref)
                .rev()
                .take_while(take_cond)
                .collect();
            blocks.reverse();
            blocks
        });

        // Chains share every block below their fork point, so without this the shared blocks would
        // be sent once per chain: up to `MAX_NON_FINALIZED_CHAIN_FORKS` copies of a chain that can
        // be `MAX_BLOCK_REORG_HEIGHT` blocks long, which overflows the channel buffer and makes the
        // listener wait on the consumer during an ordinary initial send. `chain_iter()` yields the
        // highest-work chain first, so a fork's remaining blocks still follow the shared ancestors
        // they build on.
        let mut sent_hashes = HashSet::new();

        for cv_block in new_blocks {
            if !sent_hashes.insert(cv_block.hash) {
                continue;
            }

            sender.send((cv_block.hash, cv_block.block.clone())).await?;
        }

        Ok(())
    }

    /// Spawns a task to listen for changes in the non-finalized state and sends any blocks in the non-finalized state
    /// to the caller that have not already been sent.
    ///
    /// `known_chain_tips` holds the hashes of chain tips the caller already has. On the first send
    /// only, each non-finalized chain is walked from its tip downwards and blocks are sent until a
    /// hash in this set is reached, so any block at or below a known tip on the same chain is
    /// skipped. If it is empty, every block currently in the non-finalized state is sent. After the
    /// first send, those blocks are already tracked as sent, so later sends only forward blocks that
    /// weren't in the previously seen non-finalized state.
    ///
    /// Returns a new instance of [`NonFinalizedBlocksListener`] for the caller to listen for new blocks in the non-finalized state.
    pub fn spawn(
        mut non_finalized_state_receiver: WatchReceiver<NonFinalizedState>,
        known_chain_tips: HashSet<block::Hash>,
    ) -> Self {
        let (sender, receiver) = tokio::sync::mpsc::channel(NON_FINALIZED_STATE_CHANGE_BUFFER_SIZE);

        tokio::spawn(async move {
            // `prev_non_finalized_state` starts as the current non-finalized state. The first send
            // below skips blocks at or below the caller's known chain tips; afterwards those blocks
            // are already in `prev_non_finalized_state`, so later sends only need to check it.
            let mut prev_non_finalized_state = non_finalized_state_receiver.cloned_watch_data();

            // Send the blocks the caller is missing relative to its known chain tips. This checks
            // `known_chain_tips` once; from here on those blocks are covered by the state check.
            if Self::take_and_send_blocks(&sender, &prev_non_finalized_state, |b| {
                !known_chain_tips.contains(&b.hash)
            })
            .await
            .is_err()
            {
                tracing::debug!("non-finalized blocks receiver closed, ending task");
                return;
            }

            // # Correctness
            //
            // This loop should check that the non-finalized state receiver has changed sooner
            // than the non-finalized state could possibly have changed to avoid missing updates, so
            // the logic here should be quicker than the contextual verification logic that precedes
            // commits to the non-finalized state.
            //
            // See the `NON_FINALIZED_STATE_CHANGE_BUFFER_SIZE` documentation for more details.
            loop {
                if sender.is_closed() {
                    tracing::debug!("non-finalized blocks receiver closed, ending task");
                    break;
                }

                let non_finalized_state = non_finalized_state_receiver.cloned_watch_data();

                // Send blocks that weren't in the last seen copy of the non-finalized state. The
                // caller's known tips are already covered by `prev_non_finalized_state`.
                if Self::take_and_send_blocks(&sender, &non_finalized_state, |b| {
                    !prev_non_finalized_state.any_chain_contains(&b.hash)
                })
                .await
                .is_err()
                {
                    tracing::debug!("non-finalized blocks receiver closed, ending task");
                    return;
                }

                prev_non_finalized_state = non_finalized_state;

                // Wait for the next update to the non-finalized state, or exit promptly if the
                // receiver has been dropped.
                tokio::select! {
                    biased;
                    () = sender.closed() => {
                        tracing::debug!("non-finalized blocks receiver closed, ending task");
                        break;
                    }
                    result = non_finalized_state_receiver.changed() => {
                        if let Err(error) = result {
                            warn!(
                                ?error,
                                "non-finalized state receiver closed, is Zebra shutting down?"
                            );
                            break;
                        }
                    }
                }
            }
        });

        Self(Arc::new(receiver))
    }

    /// Consumes `self`, unwrapping the inner [`Arc`] and returning the non-finalized state change channel receiver.
    ///
    /// # Panics
    ///
    /// If the `Arc` has more than one strong reference, this will panic.
    pub fn unwrap(
        self,
    ) -> tokio::sync::mpsc::Receiver<(zebra_chain::block::Hash, Arc<zebra_chain::block::Block>)>
    {
        Arc::try_unwrap(self.0).unwrap()
    }
}

impl PartialEq for NonFinalizedBlocksListener {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for NonFinalizedBlocksListener {}

#[derive(Clone, Debug, PartialEq, Eq)]
/// A response to a read-only
/// [`ReadStateService`](crate::service::ReadStateService)'s [`ReadRequest`].
pub enum ReadResponse {
    /// Response to [`ReadRequest::UsageInfo`] with the estimated disk space usage in bytes.
    UsageInfo(u64),

    /// Response to [`ReadRequest::Tip`] with the current best chain tip.
    Tip(Option<(block::Height, block::Hash)>),

    /// Response to [`ReadRequest::TipPoolValues`] with
    /// the current best chain tip and its [`ValueBalance`].
    TipPoolValues {
        /// The current best chain tip height.
        tip_height: block::Height,
        /// The current best chain tip hash.
        tip_hash: block::Hash,
        /// The value pool balance at the current best chain tip.
        value_balance: ValueBalance<NonNegative>,
    },

    /// Response to [`ReadRequest::BlockInfo`] with
    /// the block info after the specified block.
    BlockInfo(Option<BlockInfo>),

    /// Response to [`ReadRequest::Depth`] with the depth of the specified block.
    Depth(Option<u32>),

    /// Response to [`ReadRequest::Block`] with the specified block.
    Block(Option<Arc<Block>>),

    /// Response to [`ReadRequest::BlockAndSize`] with the specified block and
    /// serialized size.
    BlockAndSize(Option<(Arc<Block>, usize)>),

    /// Response to [`ReadRequest::RawBlock`] with the specified serialized block.
    RawBlock(Option<SerializedBlock>),

    /// Response to [`ReadRequest::RawBlocksByHeightRange`] with each block's height and raw Zcash
    /// consensus serialization, in ascending height order.
    RawBlocks(Vec<(block::Height, SerializedBlock)>),

    /// Response to [`ReadRequest::SpentOutputs`] with the outputs spent by the
    /// non-coinbase legacy and post-quantum inputs of the specified block, keyed by the spending
    /// [`OutPoint`](transparent::OutPoint), or `None` if the block was not found.
    ///
    /// An outpoint whose spent output could not be found in the best chain is
    /// omitted from the map.
    SpentOutputs(Option<HashMap<transparent::OutPoint, transparent::Utxo>>),

    /// The response to a `BlockHeader` request.
    BlockHeader {
        /// The header of the requested block
        header: Arc<block::Header>,
        /// The hash of the requested block
        hash: block::Hash,
        /// The height of the requested block
        height: block::Height,
        /// The hash of the next block after the requested block
        next_block_hash: Option<block::Hash>,
    },

    /// Response to [`ReadRequest::Transaction`] with the specified transaction.
    Transaction(Option<MinedTx>),

    /// Response to [`Request::Transaction`] with the specified transaction.
    AnyChainTransaction(Option<AnyTx>),

    /// Response to [`ReadRequest::AnyChainRawTransaction`] with the specified serialized transaction.
    RawTransaction(Option<SerializedTransaction>),

    /// Response to [`ReadRequest::TransactionIdsForBlock`],
    /// with an list of transaction hashes in block order,
    /// or `None` if the block was not found.
    TransactionIdsForBlock(Option<Arc<[transaction::Hash]>>),

    /// Response to [`ReadRequest::AnyChainTransactionIdsForBlock`], with an list of
    /// transaction hashes in block order and a flag indicating if the block is
    /// in the best chain, or `None` if the block was not found.
    AnyChainTransactionIdsForBlock(Option<(Arc<[transaction::Hash]>, bool)>),

    /// Response to [`ReadRequest::SpendingTransactionId`],
    /// with an list of transaction hashes in block order,
    /// or `None` if the block was not found.
    #[cfg(feature = "indexer")]
    TransactionId(Option<transaction::Hash>),

    /// Response to [`ReadRequest::BlockLocator`] with a block locator object.
    BlockLocator(Vec<block::Hash>),

    /// Response to [`ReadRequest::HeaderTip`] with the header chain tip.
    HeaderTip(Option<(block::Height, block::Hash)>),

    /// Response to [`ReadRequest::HeaderLocator`] with a block locator over the
    /// header chain, with the height of each hash.
    HeaderLocator(Vec<(block::Height, block::Hash)>),

    /// Response to [`ReadRequest::HeaderChainHashes`] with the height of the
    /// first hash, and consecutive header chain hashes from that height up.
    ///
    /// See [`Response::HeaderChainHashes`].
    HeaderChainHashes(Option<(block::Height, Vec<block::Hash>)>),

    /// The response to a `FindBlockHashes` request.
    BlockHashes(Vec<block::Hash>),

    /// The response to a `FindBlockHeaders` request.
    BlockHeaders(Vec<block::CountedHeader>),

    /// The response to a `FindForkPoint` request.
    /// Returns the height and hash of the fork point, or `None` if no locator entry is
    /// on the best chain.
    ForkPoint(Option<(block::Height, block::Hash)>),

    /// The response to a `UnspentBestChainUtxo` request, from verified blocks in the
    /// _best_ non-finalized chain, or the finalized chain.
    UnspentBestChainUtxo(Option<transparent::Utxo>),

    /// The response to an `AnyChainUtxo` request, from verified blocks in
    /// _any_ non-finalized chain, or the finalized chain.
    ///
    /// This response is purely informational, there is no guarantee that
    /// the UTXO remains unspent in the best chain.
    AnyChainUtxo(Option<transparent::Utxo>),

    /// Response to [`ReadRequest::SaplingTree`] with the specified Sapling note commitment tree.
    SaplingTree(Option<Arc<sapling::tree::NoteCommitmentTree>>),

    /// Response to [`ReadRequest::OrchardTree`] with the specified Orchard note commitment tree.
    OrchardTree(Option<Arc<orchard::tree::NoteCommitmentTree>>),

    /// Response to [`ReadRequest::IronwoodTree`] with the specified Ironwood note commitment tree.
    IronwoodTree(Option<Arc<orchard::tree::NoteCommitmentTree>>),

    /// Response to [`ReadRequest::SaplingSubtrees`] with the specified Sapling note commitment
    /// subtrees.
    SaplingSubtrees(
        BTreeMap<NoteCommitmentSubtreeIndex, NoteCommitmentSubtreeData<sapling_crypto::Node>>,
    ),

    /// Response to [`ReadRequest::OrchardSubtrees`] with the specified Orchard note commitment
    /// subtrees.
    OrchardSubtrees(
        BTreeMap<NoteCommitmentSubtreeIndex, NoteCommitmentSubtreeData<orchard::tree::Node>>,
    ),

    /// Response to [`ReadRequest::IronwoodSubtrees`] with the specified Ironwood note commitment
    /// subtrees. Ironwood reuses the Orchard note type.
    IronwoodSubtrees(
        BTreeMap<NoteCommitmentSubtreeIndex, NoteCommitmentSubtreeData<orchard::tree::Node>>,
    ),

    /// Response to [`ReadRequest::AddressBalance`] with the total balance of the addresses,
    /// the total received funds (including change), and the tip height and hash of the chain
    /// snapshot that was queried.
    AddressBalance {
        /// The total balance of the addresses.
        balance: Amount<NonNegative>,
        /// The total received funds in zatoshis, including change.
        received: u64,
        /// The tip height and hash of the chain snapshot that produced `balance` and `received`,
        /// or `None` if the state is empty.
        tip: Option<(block::Height, block::Hash)>,
    },

    /// Response to [`ReadRequest::TransactionIdsByAddresses`]
    /// with the obtained transaction ids, in the order they appear in blocks,
    /// and the tip height and hash of the chain snapshot that was queried.
    AddressesTransactionIds {
        /// The transaction IDs in chain order.
        tx_ids: BTreeMap<TransactionLocation, transaction::Hash>,
        /// The tip height and hash of the chain snapshot that produced `tx_ids`,
        /// or `None` if the state is empty.
        tip: Option<(block::Height, block::Hash)>,
    },

    /// Response to [`ReadRequest::UtxosByAddresses`] with found utxos and transaction data.
    AddressUtxos(AddressUtxos),

    /// Response to [`ReadRequest::PqKeyBalance`] with the total balance of the PQ keys, the
    /// total received funds (including change), and the tip height and hash of the chain
    /// snapshot that was queried.
    PqKeyBalance {
        /// The total balance of the PQ keys.
        balance: Amount<NonNegative>,
        /// The total received funds in zatoshis, including change.
        received: u64,
        /// The tip height and hash of the chain snapshot that produced `balance` and `received`,
        /// or `None` if the state is empty.
        tip: Option<(block::Height, block::Hash)>,
    },

    /// Response to [`ReadRequest::TransactionIdsByPqKeys`] with the transaction IDs, in the
    /// order they appear in blocks, and the tip height and hash of the chain snapshot that was
    /// queried.
    PqKeysTransactionIds {
        /// The transaction IDs in chain order.
        tx_ids: BTreeMap<TransactionLocation, transaction::Hash>,
        /// The tip height and hash of the chain snapshot that produced `tx_ids`,
        /// or `None` if the state is empty.
        tip: Option<(block::Height, block::Hash)>,
    },

    /// Response to [`ReadRequest::UtxosByPqKeys`] with the unspent PQ coins, the IDs of the
    /// transactions that create them, and the tip height and hash of the chain snapshot that
    /// was queried.
    PqKeyUtxos(PqKeyUtxos),

    /// Response to [`ReadRequest::CheckBestChainTipNullifiersAndAnchors`].
    ///
    /// Does not check transparent UTXO inputs
    ValidBestChainTipNullifiersAndAnchors,

    /// Response to [`ReadRequest::BestChainNextMedianTimePast`].
    /// Contains the median-time-past for the *next* block on the best chain.
    BestChainNextMedianTimePast(DateTime32),

    /// Response to [`ReadRequest::BestChainNextDifficulty`] with the standard proof-of-work
    /// difficulty threshold for the *next* block on the best chain, or `None` if the state
    /// is empty or the tip is at [`block::Height::MAX`].
    BestChainNextDifficulty(Option<CompactDifficulty>),

    /// Response to [`ReadRequest::BestChainBlockHash`] with the specified block hash.
    BlockHash(Option<block::Hash>),

    /// Response to [`ReadRequest::ChainInfo`] with the state
    /// information needed by the `getblocktemplate` RPC method.
    ChainInfo(GetBlockTemplateChainInfo),

    /// Response to [`ReadRequest::MiningCandidate`] with the state information needed to build
    /// a block template on top of a block that is still being verified.
    ///
    /// Its chain value pools are empty, because they depend on unverified transactions.
    MiningCandidate(Option<GetBlockTemplateChainInfo>),

    /// Response to [`ReadRequest::MiningCandidateChanges`].
    MiningCandidateChanges(MiningCandidateChanges),

    /// Response to [`ReadRequest::SolutionRate`]
    SolutionRate(Option<u128>),

    /// Response to [`ReadRequest::CheckBlockProposalValidity`], with the result of validating
    /// the proposal.
    ValidBlockProposal(Box<ContextuallyVerifiedBlock>),

    /// Response to [`ReadRequest::TipBlockSize`]
    TipBlockSize(Option<usize>),

    /// Successful response to [`ReadRequest::CheckBestTipHeader`].
    ValidBestTipHeader,

    /// Successful response to [`ReadRequest::CheckBestTipBlockCommitments`].
    ValidBestTipBlockCommitments,

    /// Response to [`ReadRequest::CheckParentBlockCommitments`].
    ParentBlockCommitments(BlockCommitments),

    /// Response to [`ReadRequest::NonFinalizedBlocksListener`]
    NonFinalizedBlocksListener(NonFinalizedBlocksListener),

    /// Response to [`ReadRequest::IsTransparentOutputSpent`]
    IsTransparentOutputSpent(bool),
}

/// Whether a header commits to its block and to the chain below it, as the answer to
/// [`ReadRequest::CheckParentBlockCommitments`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BlockCommitments {
    /// The header commits to the chain below it, and to the block's authorizing data.
    Valid,

    /// The header commits to something else. With the header of a valid block, this means that the
    /// authorizing data isn't the block's.
    Mismatch,

    /// The state has no block at the height below with the hash of the header's parent.
    ///
    /// This also covers a parent below the finalized tip, because no block can be added there.
    ParentUnknown,

    /// The header is from before NU5, so it doesn't commit to authorizing data.
    BeforeNu5,
}

/// A structure with the information needed from the state to build a `getblocktemplate` RPC response.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GetBlockTemplateChainInfo {
    // Data fetched directly from the state tip.
    //
    /// The current state tip height.
    /// The block template for the candidate block has this hash as the previous block hash.
    pub tip_hash: block::Hash,

    /// The current state tip height.
    /// The block template for the candidate block is the next block after this block.
    /// Depends on the `tip_hash`.
    pub tip_height: block::Height,

    /// The FlyClient chain history root as of the end of the chain tip block.
    /// Depends on the `tip_hash`.
    pub chain_history_root: Option<ChainHistoryMmrRootHash>,

    // Data derived from the state tip and recent blocks, and the current local clock.
    //
    /// The expected difficulty of the candidate block.
    /// Depends on the `tip_hash`, and the local clock on testnet.
    pub expected_difficulty: CompactDifficulty,

    /// The current system time, adjusted to fit within `min_time` and `max_time`.
    /// Always depends on the local clock and the `tip_hash`.
    pub cur_time: DateTime32,

    /// The mininimum time the miner can use in this block.
    /// Depends on the `tip_hash`, and the local clock on testnet.
    pub min_time: DateTime32,

    /// The maximum time the miner can use in this block.
    /// Depends on the `tip_hash`, and the local clock on testnet.
    pub max_time: DateTime32,

    /// The chain value pools after the tip block, which determine the candidate block's subsidy
    /// once the [halving-preserving issuance ZIP][zip] is active.
    /// Depends on the `tip_hash`.
    ///
    /// [zip]: https://zips.z.cash/zip-0237
    pub chain_value_pools:
        zebra_chain::value_balance::ValueBalance<zebra_chain::amount::NonNegative>,
}

/// Conversion from read-only [`ReadResponse`]s to read-write [`Response`]s.
///
/// Used to return read requests concurrently from the [`StateService`](crate::service::StateService).
impl TryFrom<ReadResponse> for Response {
    type Error = &'static str;

    fn try_from(response: ReadResponse) -> Result<Response, Self::Error> {
        match response {
            ReadResponse::Tip(height_and_hash) => Ok(Response::Tip(height_and_hash)),
            ReadResponse::Depth(depth) => Ok(Response::Depth(depth)),
            ReadResponse::BestChainNextMedianTimePast(median_time_past) => Ok(Response::BestChainNextMedianTimePast(median_time_past)),
            ReadResponse::BlockHash(hash) => Ok(Response::BlockHash(hash)),

            ReadResponse::Block(block) => Ok(Response::Block(block)),
            ReadResponse::BlockAndSize(block) => Ok(Response::BlockAndSize(block)),
            ReadResponse::BlockHeader {
                header,
                hash,
                height,
                next_block_hash
            } => Ok(Response::BlockHeader {
                header,
                hash,
                height,
                next_block_hash
            }),
            ReadResponse::Transaction(tx_info) => {
                Ok(Response::Transaction(tx_info.map(|tx_info| tx_info.tx)))
            }
            ReadResponse::AnyChainTransaction(tx) => Ok(Response::AnyChainTransaction(tx)),
            ReadResponse::UnspentBestChainUtxo(utxo) => Ok(Response::UnspentBestChainUtxo(utxo)),


            ReadResponse::AnyChainUtxo(_) => Err("ReadService does not track pending UTXOs. \
                                                  Manually unwrap the response, and handle pending UTXOs."),

            ReadResponse::BlockLocator(hashes) => Ok(Response::BlockLocator(hashes)),
            ReadResponse::HeaderTip(tip) => Ok(Response::HeaderTip(tip)),
            ReadResponse::HeaderLocator(locator) => Ok(Response::HeaderLocator(locator)),
            ReadResponse::HeaderChainHashes(hashes) => Ok(Response::HeaderChainHashes(hashes)),
            ReadResponse::BlockHashes(hashes) => Ok(Response::BlockHashes(hashes)),
            ReadResponse::BlockHeaders(headers) => Ok(Response::BlockHeaders(headers)),

            ReadResponse::ValidBestChainTipNullifiersAndAnchors => Ok(Response::ValidBestChainTipNullifiersAndAnchors),

            ReadResponse::UsageInfo(_)
            | ReadResponse::TipPoolValues { .. }
            | ReadResponse::BlockInfo(_)
            | ReadResponse::RawBlocks(_)
            | ReadResponse::TransactionIdsForBlock(_)
            | ReadResponse::RawBlock(_)
            | ReadResponse::RawTransaction(_)
            | ReadResponse::SpentOutputs(_)
            | ReadResponse::AnyChainTransactionIdsForBlock(_)
            | ReadResponse::SaplingTree(_)
            | ReadResponse::OrchardTree(_)
            | ReadResponse::IronwoodTree(_)
            | ReadResponse::SaplingSubtrees(_)
            | ReadResponse::OrchardSubtrees(_)
            | ReadResponse::IronwoodSubtrees(_)
            | ReadResponse::AddressBalance { .. }
            | ReadResponse::AddressesTransactionIds { .. }
            | ReadResponse::AddressUtxos(_)
            | ReadResponse::PqKeyBalance { .. }
            | ReadResponse::PqKeysTransactionIds { .. }
            | ReadResponse::PqKeyUtxos(_)
            | ReadResponse::ChainInfo(_)
            | ReadResponse::MiningCandidate(_)
            | ReadResponse::MiningCandidateChanges(_)
            | ReadResponse::BestChainNextDifficulty(_)
            | ReadResponse::NonFinalizedBlocksListener(_)
            | ReadResponse::IsTransparentOutputSpent(_)
            | ReadResponse::ForkPoint(_) => {
                Err("there is no corresponding Response for this ReadResponse")
            }

            #[cfg(feature = "indexer")]
            ReadResponse::TransactionId(_) => Err("there is no corresponding Response for this ReadResponse"),

            ReadResponse::ValidBlockProposal(block) => Ok(Response::ValidBlockProposal(block)),

            ReadResponse::SolutionRate(_)
            | ReadResponse::TipBlockSize(_)
            | ReadResponse::ValidBestTipHeader
            | ReadResponse::ValidBestTipBlockCommitments
            | ReadResponse::ParentBlockCommitments(_) => {
                Err("there is no corresponding Response for this ReadResponse")
            }
        }
    }
}
