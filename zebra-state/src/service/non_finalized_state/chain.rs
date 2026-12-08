//! [`Chain`] implements a single non-finalized blockchain,
//! starting at the finalized tip.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ops::{Bound, Deref, DerefMut, RangeBounds, RangeInclusive},
    sync::Arc,
};

use chrono::{DateTime, Utc};
use mset::MultiSet;
use tracing::instrument;

use zebra_chain::{
    amount::{Amount, NegativeAllowed, NonNegative},
    block::{self, Height},
    block_info::BlockInfo,
    history_tree::HistoryTree,
    ironwood, orchard,
    parallel::tree::NoteCommitmentTrees,
    parameters::Network,
    primitives::zcash_history::BlockCommitmentTreeRoots,
    sapling,
    serialization::ZcashSerialize as _,
    sprout,
    subtree::{NoteCommitmentSubtree, NoteCommitmentSubtreeData, NoteCommitmentSubtreeIndex},
    transaction::{self, Transaction},
    transparent,
    value_balance::ValueBalance,
    work::{difficulty::PartialCumulativeWork, equihash::Solution},
};

use crate::{
    request::Treestate, service::check, ContextuallyVerifiedBlock, HashOrHeight, OutputLocation,
    TransactionLocation, ValidateContextError,
};

#[cfg(feature = "indexer")]
use crate::request::Spend;

use self::index::{AddressBlockTransfers, BlockTransparentTransfers, TransferKey};

pub mod index;

/// A single non-finalized partial chain, from the child of the finalized tip,
/// to a non-finalized chain tip.
#[derive(Clone, Debug, Default)]
pub struct Chain {
    // Config
    //
    /// The configured network for this chain.
    network: Network,

    /// The internal state of this chain.
    inner: ChainInner,

    /// In-memory tie-break preference for this tip, cleared when extending or forking the chain.
    pub(super) is_precious: bool,

    // Diagnostics
    //
    /// The last height this chain forked at. Diagnostics only.
    ///
    /// This field is only used for metrics. It is not consensus-critical, and it is not checked for
    /// equality.
    ///
    /// We keep the same last fork height in both sides of a clone, because every new block clones a
    /// chain, even if it's just growing that chain.
    ///
    /// # Note
    ///
    /// Most diagnostics are implemented on the `NonFinalizedState`, rather than each chain. Some
    /// diagnostics only use the best chain, and others need to modify the Chain state, but that's
    /// difficult with `Arc<Chain>`s.
    pub(super) last_fork_height: Option<Height>,

    /// Estimates of the transaction, spend, and nullifier entries this chain no longer shares
    /// with other chains, because it removed blocks from its maps separately from them, or
    /// rebuilt them. Keyed by the chain's tip height when the entries were detached.
    ///
    /// Once the chain finalizes past that height, it has removed every entry it held at the time,
    /// rewriting the map paths it detached, so the estimate is retired.
    ///
    /// It is not checked for equality.
    detached_index_entries: BTreeMap<block::Height, usize>,

    /// The transaction, spend, and nullifier entries this chain removed separately from the best
    /// chain since it last rebuilt its maps from it.
    ///
    /// It is not checked for equality.
    pub(crate) index_removals_since_rebuild: usize,
}

/// Spending transaction id type when the `indexer` feature is selected.
#[cfg(feature = "indexer")]
pub(crate) type SpendingTransactionId = transaction::Hash;

/// Spending transaction id type when the `indexer` feature is not selected.
#[cfg(not(feature = "indexer"))]
pub(crate) type SpendingTransactionId = ();

/// The internal state of [`Chain`].
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ChainInner {
    // Blocks, heights, hashes, and transaction locations
    //
    /// The contextually valid blocks which form this non-finalized partial chain, in height order.
    ///
    /// Records are immutable once pushed, so snapshots share them.
    pub(crate) blocks: BTreeMap<block::Height, Arc<ContextuallyVerifiedBlock>>,

    /// An index of block heights for each block hash in `blocks`.
    pub height_by_hash: HashMap<block::Hash, block::Height>,

    // Indexes that grow with the transactions, spends, and nullifiers in `blocks` are persistent
    // maps. Every commit and fork clones its parent chain, because readers' snapshots still hold
    // it, and these clones share the unchanged entries instead of copying them.
    //
    /// An index of [`TransactionLocation`]s for each transaction hash in `blocks`.
    pub(crate) tx_loc_by_hash: imbl::HashMap<transaction::Hash, TransactionLocation>,

    // Transparent outputs and spends
    //
    /// The spending transaction ids by [`transparent::OutPoint`]s spent by `blocks`,
    /// including spent outputs created by earlier transactions or blocks in the chain.
    ///
    /// Note: Spending transaction ids are only tracked when the `indexer` feature is selected.
    pub(crate) spent_utxos: imbl::HashMap<transparent::OutPoint, SpendingTransactionId>,

    // Note commitment trees
    //
    /// The Sprout note commitment tree for each anchor.
    /// This is required for interstitial states.
    ///
    /// When a chain is forked from the finalized tip, also contains the finalized tip root.
    /// This extra root is removed when the first non-finalized block is committed.
    pub(crate) sprout_trees_by_anchor:
        HashMap<sprout::tree::Root, Arc<sprout::tree::NoteCommitmentTree>>,
    /// The Sprout note commitment tree for each height.
    ///
    /// When a chain is forked from the finalized tip, also contains the finalized tip tree.
    /// This extra tree is removed when the first non-finalized block is committed.
    pub(crate) sprout_trees_by_height:
        BTreeMap<block::Height, Arc<sprout::tree::NoteCommitmentTree>>,

    /// The Sapling note commitment tree for each height.
    ///
    /// When a chain is forked from the finalized tip, also contains the finalized tip tree.
    /// This extra tree is removed when the first non-finalized block is committed.
    pub(crate) sapling_trees_by_height:
        BTreeMap<block::Height, Arc<sapling::tree::NoteCommitmentTree>>,

    /// The Orchard note commitment tree for each height.
    ///
    /// When a chain is forked from the finalized tip, also contains the finalized tip tree.
    /// This extra tree is removed when the first non-finalized block is committed.
    pub(crate) orchard_trees_by_height:
        BTreeMap<block::Height, Arc<orchard::tree::NoteCommitmentTree>>,

    /// The Ironwood note commitment tree for each height (NU6.3).
    ///
    /// Ironwood reuses the Orchard tree type. When a chain is forked from the finalized tip, also
    /// contains the finalized tip tree, which is removed when the first non-finalized block is
    /// committed.
    pub(crate) ironwood_trees_by_height:
        BTreeMap<block::Height, Arc<orchard::tree::NoteCommitmentTree>>,

    // History trees
    //
    /// The ZIP-221 history tree for each height, including all finalized blocks,
    /// and the non-finalized `blocks` below that height in this chain.
    ///
    /// When a chain is forked from the finalized tip, also contains the finalized tip tree.
    /// This extra tree is removed when the first non-finalized block is committed.
    pub(crate) history_trees_by_height: BTreeMap<block::Height, Arc<HistoryTree>>,

    // Anchors
    //
    /// The Sprout anchors created by `blocks`.
    ///
    /// When a chain is forked from the finalized tip, also contains the finalized tip root.
    /// This extra root is removed when the first non-finalized block is committed.
    pub(crate) sprout_anchors: MultiSet<sprout::tree::Root>,
    /// The Sprout anchors created by each block in `blocks`.
    ///
    /// When a chain is forked from the finalized tip, also contains the finalized tip root.
    /// This extra root is removed when the first non-finalized block is committed.
    pub(crate) sprout_anchors_by_height: BTreeMap<block::Height, sprout::tree::Root>,

    /// The Sapling anchors created by `blocks`.
    ///
    /// When a chain is forked from the finalized tip, also contains the finalized tip root.
    /// This extra root is removed when the first non-finalized block is committed.
    pub(crate) sapling_anchors: MultiSet<sapling::tree::Root>,
    /// The Sapling anchors created by each block in `blocks`.
    ///
    /// When a chain is forked from the finalized tip, also contains the finalized tip root.
    /// This extra root is removed when the first non-finalized block is committed.
    pub(crate) sapling_anchors_by_height: BTreeMap<block::Height, sapling::tree::Root>,
    /// A list of Sapling subtrees completed in the non-finalized state
    pub(crate) sapling_subtrees:
        BTreeMap<NoteCommitmentSubtreeIndex, NoteCommitmentSubtreeData<sapling_crypto::Node>>,

    /// The Orchard anchors created by `blocks`.
    ///
    /// When a chain is forked from the finalized tip, also contains the finalized tip root.
    /// This extra root is removed when the first non-finalized block is committed.
    pub(crate) orchard_anchors: MultiSet<orchard::tree::Root>,
    /// The Orchard anchors created by each block in `blocks`.
    ///
    /// When a chain is forked from the finalized tip, also contains the finalized tip root.
    /// This extra root is removed when the first non-finalized block is committed.
    pub(crate) orchard_anchors_by_height: BTreeMap<block::Height, orchard::tree::Root>,
    /// A list of Orchard subtrees completed in the non-finalized state
    pub(crate) orchard_subtrees:
        BTreeMap<NoteCommitmentSubtreeIndex, NoteCommitmentSubtreeData<orchard::tree::Node>>,

    /// The Ironwood anchors created by `blocks` (NU6.3). Reuses the Orchard tree root type.
    ///
    /// When a chain is forked from the finalized tip, also contains the finalized tip root, which
    /// is removed when the first non-finalized block is committed.
    pub(crate) ironwood_anchors: MultiSet<orchard::tree::Root>,
    /// The Ironwood anchors created by each block in `blocks`.
    pub(crate) ironwood_anchors_by_height: BTreeMap<block::Height, orchard::tree::Root>,
    /// A list of Ironwood subtrees completed in the non-finalized state.
    pub(crate) ironwood_subtrees:
        BTreeMap<NoteCommitmentSubtreeIndex, NoteCommitmentSubtreeData<orchard::tree::Node>>,

    // Nullifiers
    //
    /// The Sprout nullifiers revealed by `blocks` and, if the `indexer` feature is selected,
    /// the id of the transaction that revealed them.
    pub(crate) sprout_nullifiers: imbl::HashMap<sprout::Nullifier, SpendingTransactionId>,
    /// The Sapling nullifiers revealed by `blocks` and, if the `indexer` feature is selected,
    /// the id of the transaction that revealed them.
    pub(crate) sapling_nullifiers: imbl::HashMap<sapling::Nullifier, SpendingTransactionId>,
    /// The Orchard nullifiers revealed by `blocks` and, if the `indexer` feature is selected,
    /// the id of the transaction that revealed them.
    pub(crate) orchard_nullifiers: imbl::HashMap<orchard::Nullifier, SpendingTransactionId>,
    /// The Ironwood nullifiers revealed by `blocks` and, if the `indexer` feature is selected,
    /// the id of the transaction that revealed them.
    pub(crate) ironwood_nullifiers: imbl::HashMap<ironwood::Nullifier, SpendingTransactionId>,

    // Transparent Transfers
    // TODO: move to the transparent section
    //
    /// The transparent address changes of each block in `blocks`, shared with every chain that
    /// contains the block.
    pub(crate) transparent_transfers_by_height: BTreeMap<Height, Arc<BlockTransparentTransfers>>,

    /// The transaction, spend, and nullifier index entries that each block in `blocks` adds.
    pub(crate) index_entries_by_height: BTreeMap<Height, usize>,

    // Chain Work
    //
    /// The cumulative work represented by `blocks`.
    ///
    /// Since the best chain is determined by the largest cumulative work,
    /// the work represented by finalized blocks can be ignored,
    /// because they are common to all non-finalized chains.
    pub(super) partial_cumulative_work: PartialCumulativeWork,

    // Chain Pools
    //
    /// The chain value pool balances of the tip of this [`Chain`], including the block value pool
    /// changes from all finalized blocks, and the non-finalized blocks in this chain.
    ///
    /// When a new chain is created from the finalized tip, it is initialized with the finalized tip
    /// chain value pool balances.
    pub(crate) chain_value_pools: ValueBalance<NonNegative>,
    /// The block info after the given block height.
    pub(crate) block_info_by_height: BTreeMap<block::Height, BlockInfo>,
}

impl Chain {
    /// Create a new Chain with the given finalized tip trees and network.
    ///
    /// The subtree fields of `note_commitment_trees` are unused: a forked chain starts tracking
    /// subtrees from empty and fills them from its own block commits.
    pub(crate) fn new(
        network: &Network,
        finalized_tip_height: Height,
        note_commitment_trees: NoteCommitmentTrees,
        history_tree: Arc<HistoryTree>,
        finalized_tip_chain_value_pools: ValueBalance<NonNegative>,
    ) -> Self {
        // Passing the trees in a named struct (rather than four adjacent positional arguments, two
        // of them the same `Arc<orchard::tree::NoteCommitmentTree>` type) makes an orchard/ironwood
        // swap a compile error instead of silent tree corruption.
        let NoteCommitmentTrees {
            sprout: sprout_note_commitment_tree,
            sapling: sapling_note_commitment_tree,
            orchard: orchard_note_commitment_tree,
            ironwood: ironwood_note_commitment_tree,
            ..
        } = note_commitment_trees;

        let inner = ChainInner {
            blocks: Default::default(),
            height_by_hash: Default::default(),
            tx_loc_by_hash: Default::default(),
            spent_utxos: Default::default(),
            sprout_anchors: MultiSet::new(),
            sprout_anchors_by_height: Default::default(),
            sprout_trees_by_anchor: Default::default(),
            sprout_trees_by_height: Default::default(),
            sapling_anchors: MultiSet::new(),
            sapling_anchors_by_height: Default::default(),
            sapling_trees_by_height: Default::default(),
            sapling_subtrees: Default::default(),
            orchard_anchors: MultiSet::new(),
            orchard_anchors_by_height: Default::default(),
            orchard_trees_by_height: Default::default(),
            orchard_subtrees: Default::default(),
            ironwood_anchors: MultiSet::new(),
            ironwood_anchors_by_height: Default::default(),
            ironwood_trees_by_height: Default::default(),
            ironwood_subtrees: Default::default(),
            sprout_nullifiers: Default::default(),
            sapling_nullifiers: Default::default(),
            orchard_nullifiers: Default::default(),
            ironwood_nullifiers: Default::default(),
            transparent_transfers_by_height: Default::default(),
            index_entries_by_height: Default::default(),
            partial_cumulative_work: Default::default(),
            history_trees_by_height: Default::default(),
            chain_value_pools: finalized_tip_chain_value_pools,
            block_info_by_height: Default::default(),
        };

        let mut chain = Self {
            network: network.clone(),
            inner,
            is_precious: false,
            last_fork_height: None,
            detached_index_entries: Default::default(),
            index_removals_since_rebuild: 0,
        };

        chain.add_sprout_tree_and_anchor(finalized_tip_height, sprout_note_commitment_tree);
        chain.add_sapling_tree_and_anchor(finalized_tip_height, sapling_note_commitment_tree);
        chain.add_orchard_tree_and_anchor(finalized_tip_height, orchard_note_commitment_tree);
        chain.add_ironwood_tree_and_anchor(finalized_tip_height, ironwood_note_commitment_tree);
        chain.add_history_tree(finalized_tip_height, history_tree);

        chain
    }

    /// Is the internal state of `self` the same as `other`?
    ///
    /// [`Chain`] has custom [`Eq`] and [`Ord`] implementations based on proof of work,
    /// which are used to select the best chain. So we can't derive [`Eq`] for [`Chain`].
    ///
    /// Unlike the custom trait impls, this method returns `true` if the entire internal state
    /// of two chains is equal.
    ///
    /// If the internal states are different, it returns `false`,
    /// even if the blocks in the two chains are equal.
    #[cfg(any(test, feature = "proptest-impl"))]
    pub fn eq_internal_state(&self, other: &Chain) -> bool {
        self.inner == other.inner && self.is_precious == other.is_precious
    }

    /// Returns the last fork height if that height is still in the non-finalized state.
    /// Otherwise, if that fork has been finalized, returns `None`.
    #[allow(dead_code)]
    pub fn recent_fork_height(&self) -> Option<Height> {
        self.last_fork_height
            .filter(|last| last >= &self.non_finalized_root_height())
    }

    /// Returns this chain fork's length, if its fork is still in the non-finalized state.
    /// Otherwise, if the fork has been finalized, returns `None`.
    #[allow(dead_code)]
    pub fn recent_fork_length(&self) -> Option<u32> {
        let fork_length = self.non_finalized_tip_height() - self.recent_fork_height()?;

        // If the fork is above the tip, it is invalid, so just return `None`
        // (Ignoring invalid data is ok because this is metrics-only code.)
        fork_length.try_into().ok()
    }

    /// Push a contextually valid non-finalized block into this chain as the new tip.
    ///
    /// If the block is invalid, drops this chain, and returns an error.
    ///
    /// The state service must also complete its other contextual checks, including reserve-funded
    /// subsidy and miner fees. This method validates the chain updates in
    /// [`Self::update_chain_tip_with`]; success alone does not establish contextual validity.
    #[instrument(level = "debug", skip(self, block), fields(block = %block.block))]
    pub fn push(self, block: ContextuallyVerifiedBlock) -> Result<Chain, ValidateContextError> {
        self.push_with_trees(block, None)
    }

    /// Pushes `block` like [`Self::push`], reusing the `precomputed` note commitment trees if
    /// they were computed from the same block body and this chain's tip trees.
    pub(crate) fn push_with_trees(
        mut self,
        block: ContextuallyVerifiedBlock,
        precomputed: Option<&crate::service::precomputed_trees::PrecomputedTrees>,
    ) -> Result<Chain, ValidateContextError> {
        // update cumulative data members
        let entries_before = self.shared_map_entry_count();
        self.update_chain_tip_with_block_parallel(&block, precomputed)?;
        let block_entries = self.shared_map_entry_count() - entries_before;
        self.index_entries_by_height
            .insert(block.height, block_entries);

        tracing::debug!(block = %block.block, "adding block to chain");
        self.blocks.insert(block.height, Arc::new(block));
        self.is_precious = false;

        Ok(self)
    }

    /// Pops the lowest height block of the non-finalized portion of a chain,
    /// and returns it with its associated treestate.
    #[instrument(level = "debug", skip(self))]
    pub(crate) fn pop_root(&mut self) -> (Arc<ContextuallyVerifiedBlock>, Treestate) {
        // Obtain the lowest height.
        let block_height = self.non_finalized_root_height();

        // Obtain the treestate associated with the block being finalized.
        let treestate = self
            .treestate(block_height.into())
            .expect("The treestate must be present for the root height.");

        if treestate.note_commitment_trees.sapling_subtree.is_some() {
            self.sapling_subtrees.pop_first();
        }

        if treestate.note_commitment_trees.orchard_subtree.is_some() {
            self.orchard_subtrees.pop_first();
        }

        if treestate.note_commitment_trees.ironwood_subtree.is_some() {
            self.ironwood_subtrees.pop_first();
        }

        // Remove the lowest height block from `self.blocks`.
        let block = self
            .blocks
            .remove(&block_height)
            .expect("only called while blocks is populated");
        self.index_entries_by_height.remove(&block_height);

        // Update cumulative data members.
        self.revert_chain_with(block.as_ref(), RevertPosition::Root);

        if let Some(root_height) = self.blocks.keys().next().copied() {
            self.detached_index_entries = self.detached_index_entries.split_off(&root_height);
        } else {
            self.detached_index_entries.clear();
        }

        (block, treestate)
    }

    /// Returns the block at the provided height and all of its descendant blocks.
    pub fn child_blocks(&self, block_height: &block::Height) -> Vec<ContextuallyVerifiedBlock> {
        self.blocks
            .range(block_height..)
            .map(|(_h, block)| block.as_ref().clone())
            .collect()
    }

    /// Returns a new chain without the invalidated block or its descendants.
    pub fn invalidate_block(
        &self,
        block_hash: block::Hash,
    ) -> Option<(Self, Vec<ContextuallyVerifiedBlock>)> {
        let block_height = self.height_by_hash(block_hash)?;
        let mut new_chain = self.fork(block_hash)?;
        new_chain.pop_tip();
        // The new chain ends at the invalidated block's parent, so it can't have forked above it.
        new_chain.last_fork_height = self.last_fork_height.min(block_height.previous().ok());
        Some((new_chain, self.child_blocks(&block_height)))
    }

    /// Returns the height of the chain root.
    pub fn non_finalized_root_height(&self) -> block::Height {
        self.blocks
            .keys()
            .next()
            .cloned()
            .expect("only called while blocks is populated")
    }

    /// Fork and return a chain at the block with the given `fork_tip`, if it is part of this
    /// chain. Otherwise, if this chain does not contain `fork_tip`, returns `None`.
    pub fn fork(&self, fork_tip: block::Hash) -> Option<Self> {
        if !self.height_by_hash.contains_key(&fork_tip) {
            return None;
        }

        let mut forked = self.clone();
        forked.is_precious = false;

        // Revert blocks above the fork
        while forked.non_finalized_tip_hash() != fork_tip {
            forked.detach_index_entries_at(forked.non_finalized_tip_height());
            forked.pop_tip();

            forked.last_fork_height = Some(forked.non_finalized_tip_height());
        }

        Some(forked)
    }

    /// Returns the [`Network`] for this chain.
    pub fn network(&self) -> Network {
        self.network.clone()
    }

    /// Returns the [`ContextuallyVerifiedBlock`] with [`block::Hash`] or
    /// [`Height`], if it exists in this chain.
    pub fn block(&self, hash_or_height: HashOrHeight) -> Option<&ContextuallyVerifiedBlock> {
        let height =
            hash_or_height.height_or_else(|hash| self.height_by_hash.get(&hash).cloned())?;

        self.blocks.get(&height).map(Arc::as_ref)
    }

    /// Returns the [`Transaction`] with [`transaction::Hash`], if it exists in this chain.
    pub fn transaction(
        &self,
        hash: transaction::Hash,
    ) -> Option<(&Arc<Transaction>, block::Height, DateTime<Utc>)> {
        self.tx_loc_by_hash.get(&hash).map(|tx_loc| {
            (
                &self.blocks[&tx_loc.height].block.transactions[tx_loc.index.as_usize()],
                tx_loc.height,
                self.blocks[&tx_loc.height].block.header.time,
            )
        })
    }

    /// Returns the [`Transaction`] at [`TransactionLocation`], if it exists in this chain.
    #[allow(dead_code)]
    pub fn transaction_by_loc(&self, tx_loc: TransactionLocation) -> Option<&Arc<Transaction>> {
        self.blocks
            .get(&tx_loc.height)?
            .block
            .transactions
            .get(tx_loc.index.as_usize())
    }

    /// Returns the [`transaction::Hash`] for the transaction at [`TransactionLocation`],
    /// if it exists in this chain.
    pub fn transaction_hash_by_loc(
        &self,
        tx_loc: TransactionLocation,
    ) -> Option<&transaction::Hash> {
        self.blocks
            .get(&tx_loc.height)?
            .transaction_hashes
            .get(tx_loc.index.as_usize())
    }

    /// Returns the [`transaction::Hash`]es in the block with `hash_or_height`,
    /// if it exists in this chain.
    ///
    /// Hashes are returned in block order.
    ///
    /// Returns `None` if the block is not found.
    pub fn transaction_hashes_for_block(
        &self,
        hash_or_height: HashOrHeight,
    ) -> Option<Arc<[transaction::Hash]>> {
        let transaction_hashes = self.block(hash_or_height)?.transaction_hashes.clone();

        Some(transaction_hashes)
    }

    /// Returns the [`block::Hash`] for `height`, if it exists in this chain.
    pub fn hash_by_height(&self, height: Height) -> Option<block::Hash> {
        let hash = self.blocks.get(&height)?.hash;

        Some(hash)
    }

    /// Returns the [`Height`] for `hash`, if it exists in this chain.
    pub fn height_by_hash(&self, hash: block::Hash) -> Option<Height> {
        self.height_by_hash.get(&hash).cloned()
    }

    /// Returns true is the chain contains the given block hash.
    /// Returns false otherwise.
    pub fn contains_block_hash(&self, hash: block::Hash) -> bool {
        self.height_by_hash.contains_key(&hash)
    }

    /// Returns true is the chain contains the given block height.
    /// Returns false otherwise.
    pub fn contains_block_height(&self, height: Height) -> bool {
        self.blocks.contains_key(&height)
    }

    /// Returns true is the chain contains the given block hash or height.
    /// Returns false otherwise.
    #[allow(dead_code)]
    pub fn contains_hash_or_height(&self, hash_or_height: impl Into<HashOrHeight>) -> bool {
        use HashOrHeight::*;

        let hash_or_height = hash_or_height.into();

        match hash_or_height {
            Hash(hash) => self.contains_block_hash(hash),
            Height(height) => self.contains_block_height(height),
        }
    }

    /// Returns the non-finalized tip block height and hash.
    pub fn non_finalized_tip(&self) -> (Height, block::Hash) {
        (
            self.non_finalized_tip_height(),
            self.non_finalized_tip_hash(),
        )
    }

    /// Returns the non-finalized tip block height, hash, and total pool value balances.
    pub fn non_finalized_tip_with_value_balance(
        &self,
    ) -> (Height, block::Hash, ValueBalance<NonNegative>) {
        (
            self.non_finalized_tip_height(),
            self.non_finalized_tip_hash(),
            self.chain_value_pools,
        )
    }

    /// Returns the total pool balance after the block specified by
    /// [`HashOrHeight`], if it exists in the non-finalized [`Chain`].
    pub fn block_info(&self, hash_or_height: HashOrHeight) -> Option<BlockInfo> {
        let height =
            hash_or_height.height_or_else(|hash| self.height_by_hash.get(&hash).cloned())?;

        self.block_info_by_height.get(&height).cloned()
    }

    /// Returns the Sprout note commitment tree of the tip of this [`Chain`],
    /// including all finalized notes, and the non-finalized notes in this chain.
    ///
    /// If the chain is empty, instead returns the tree of the finalized tip,
    /// which was supplied in [`Chain::new()`]
    ///
    /// # Panics
    ///
    /// If this chain has no sprout trees. (This should be impossible.)
    pub fn sprout_note_commitment_tree_for_tip(&self) -> Arc<sprout::tree::NoteCommitmentTree> {
        self.sprout_trees_by_height
            .last_key_value()
            .expect("only called while sprout_trees_by_height is populated")
            .1
            .clone()
    }

    /// Returns the Sprout [`NoteCommitmentTree`](sprout::tree::NoteCommitmentTree) specified by
    /// a [`HashOrHeight`], if it exists in the non-finalized [`Chain`].
    pub fn sprout_tree(
        &self,
        hash_or_height: HashOrHeight,
    ) -> Option<Arc<sprout::tree::NoteCommitmentTree>> {
        let height =
            hash_or_height.height_or_else(|hash| self.height_by_hash.get(&hash).cloned())?;

        self.sprout_trees_by_height
            .range(..=height)
            .next_back()
            .map(|(_height, tree)| tree.clone())
    }

    /// Adds the Sprout `tree` to the tree and anchor indexes at `height`.
    ///
    /// `height` can be either:
    ///
    /// - the height of a new block that has just been added to the chain tip, or
    /// - the finalized tip height—the height of the parent of the first block of a new chain.
    ///
    /// Stores only the first tree in each series of identical trees.
    ///
    /// # Panics
    ///
    /// - If there's a tree already stored at `height`.
    /// - If there's an anchor already stored at `height`.
    fn add_sprout_tree_and_anchor(
        &mut self,
        height: Height,
        tree: Arc<sprout::tree::NoteCommitmentTree>,
    ) {
        // Having updated all the note commitment trees and nullifier sets in
        // this block, the roots of the note commitment trees as of the last
        // transaction are the anchor treestates of this block.
        //
        // Use the previously cached root which was calculated in parallel.
        let anchor = tree.root();
        trace!(?height, ?anchor, "adding sprout tree");

        // Add the new tree only if:
        //
        // - it differs from the previous one, or
        // - there's no previous tree.
        if height.is_min()
            || self
                .sprout_tree(height.previous().expect("prev height").into())
                .is_none_or(|prev_tree| prev_tree != tree)
        {
            assert_eq!(
                self.sprout_trees_by_height.insert(height, tree.clone()),
                None,
                "incorrect overwrite of sprout tree: trees must be reverted then inserted",
            );
        }

        // Store the root.
        assert_eq!(
            self.sprout_anchors_by_height.insert(height, anchor),
            None,
            "incorrect overwrite of sprout anchor: anchors must be reverted then inserted",
        );

        // Multiple inserts are expected here,
        // because the anchors only change if a block has shielded transactions.
        self.sprout_anchors.insert(anchor);
        self.sprout_trees_by_anchor.insert(anchor, tree);
    }

    /// Removes the Sprout tree and anchor indexes at `height`.
    ///
    /// `height` can be at two different [`RevertPosition`]s in the chain:
    ///
    /// - a tip block above a chain fork—only the tree and anchor at that height are removed, or
    /// - a root block—all trees and anchors at and below that height are removed, including
    ///   temporary finalized tip trees.
    ///
    ///   # Panics
    ///
    ///  - If the anchor being removed is not present.
    ///  - If there is no tree at `height`.
    fn remove_sprout_tree_and_anchor(&mut self, position: RevertPosition, height: Height) {
        let (removed_heights, highest_removed_tree) = if position == RevertPosition::Root {
            (
                // Remove all trees and anchors at or below the removed block.
                // This makes sure the temporary trees from finalized tip forks are removed.
                self.sprout_anchors_by_height
                    .keys()
                    .cloned()
                    .filter(|index_height| *index_height <= height)
                    .collect(),
                // Cache the highest (rightmost) tree before its removal.
                self.sprout_tree(height.into()),
            )
        } else {
            // Just remove the reverted tip trees and anchors.
            // We don't need to cache the highest (rightmost) tree.
            (vec![height], None)
        };

        for height in &removed_heights {
            let anchor = self
                .sprout_anchors_by_height
                .remove(height)
                .expect("Sprout anchor must be present if block was added to chain");

            self.sprout_trees_by_height.remove(height);

            trace!(?height, ?position, ?anchor, "removing sprout tree");

            // Multiple removals are expected here,
            // because the anchors only change if a block has shielded transactions.
            assert!(
                self.sprout_anchors.remove(&anchor),
                "Sprout anchor must be present if block was added to chain"
            );
            if !self.sprout_anchors.contains(&anchor) {
                self.sprout_trees_by_anchor.remove(&anchor);
            }
        }

        // # Invariant
        //
        // The height following after the removed heights in a non-empty non-finalized state must
        // always have its tree.
        //
        // The loop above can violate the invariant, and if `position` is [`RevertPosition::Root`],
        // it will always violate the invariant. We restore the invariant by storing the highest
        // (rightmost) removed tree just above `height` if there is no tree at that height.
        if !self.is_empty() && height < self.non_finalized_tip_height() {
            let next_height = height
                .next()
                .expect("Zebra should never reach the max height in normal operation.");

            self.sprout_trees_by_height
                .entry(next_height)
                .or_insert_with(|| {
                    highest_removed_tree.expect("There should be a cached removed tree.")
                });
        }
    }

    /// Returns the Sapling note commitment tree of the tip of this [`Chain`],
    /// including all finalized notes, and the non-finalized notes in this chain.
    ///
    /// If the chain is empty, instead returns the tree of the finalized tip,
    /// which was supplied in [`Chain::new()`]
    ///
    /// # Panics
    ///
    /// If this chain has no sapling trees. (This should be impossible.)
    pub fn sapling_note_commitment_tree_for_tip(&self) -> Arc<sapling::tree::NoteCommitmentTree> {
        self.sapling_trees_by_height
            .last_key_value()
            .expect("only called while sapling_trees_by_height is populated")
            .1
            .clone()
    }

    /// Returns the Sapling [`NoteCommitmentTree`](sapling::tree::NoteCommitmentTree) specified
    /// by a [`HashOrHeight`], if it exists in the non-finalized [`Chain`].
    pub fn sapling_tree(
        &self,
        hash_or_height: HashOrHeight,
    ) -> Option<Arc<sapling::tree::NoteCommitmentTree>> {
        let height =
            hash_or_height.height_or_else(|hash| self.height_by_hash.get(&hash).cloned())?;

        self.sapling_trees_by_height
            .range(..=height)
            .next_back()
            .map(|(_height, tree)| tree.clone())
    }

    /// Returns the Sapling [`NoteCommitmentSubtree`] that was completed at a block with
    /// [`HashOrHeight`], if it exists in the non-finalized [`Chain`].
    ///
    /// # Concurrency
    ///
    /// This method should not be used to get subtrees in concurrent code by height,
    /// because the same heights in different chain forks can have different subtrees.
    pub fn sapling_subtree(
        &self,
        hash_or_height: HashOrHeight,
    ) -> Option<NoteCommitmentSubtree<sapling_crypto::Node>> {
        let height =
            hash_or_height.height_or_else(|hash| self.height_by_hash.get(&hash).cloned())?;

        self.sapling_subtrees
            .iter()
            .find(|(_index, subtree)| subtree.end_height == height)
            .map(|(index, subtree)| subtree.with_index(*index))
    }

    /// Returns a list of Sapling [`NoteCommitmentSubtree`]s in the provided range.
    ///
    /// Unlike the finalized state and `ReadRequest::SaplingSubtrees`, the returned subtrees
    /// can start after `start_index`. These subtrees are continuous up to the tip.
    ///
    /// There is no API for retrieving single subtrees by index, because it can accidentally be
    /// used to create an inconsistent list of subtrees after concurrent non-finalized and
    /// finalized updates.
    pub fn sapling_subtrees_in_range(
        &self,
        range: impl std::ops::RangeBounds<NoteCommitmentSubtreeIndex>,
    ) -> BTreeMap<NoteCommitmentSubtreeIndex, NoteCommitmentSubtreeData<sapling_crypto::Node>> {
        self.sapling_subtrees
            .range(range)
            .map(|(index, subtree)| (*index, *subtree))
            .collect()
    }

    /// Returns the Sapling [`NoteCommitmentSubtree`] if it was completed at the tip height.
    pub fn sapling_subtree_for_tip(&self) -> Option<NoteCommitmentSubtree<sapling_crypto::Node>> {
        if !self.is_empty() {
            let tip = self.non_finalized_tip_height();
            self.sapling_subtree(tip.into())
        } else {
            None
        }
    }

    /// Adds the Sapling `tree` to the tree and anchor indexes at `height`.
    ///
    /// `height` can be either:
    ///
    /// - the height of a new block that has just been added to the chain tip, or
    /// - the finalized tip height—the height of the parent of the first block of a new chain.
    ///
    /// Stores only the first tree in each series of identical trees.
    ///
    /// # Panics
    ///
    /// - If there's a tree already stored at `height`.
    /// - If there's an anchor already stored at `height`.
    fn add_sapling_tree_and_anchor(
        &mut self,
        height: Height,
        tree: Arc<sapling::tree::NoteCommitmentTree>,
    ) {
        let anchor = tree.root();
        trace!(?height, ?anchor, "adding sapling tree");

        // Add the new tree only if:
        //
        // - it differs from the previous one, or
        // - there's no previous tree.
        if height.is_min()
            || self
                .sapling_tree(height.previous().expect("prev height").into())
                .is_none_or(|prev_tree| prev_tree != tree)
        {
            assert_eq!(
                self.sapling_trees_by_height.insert(height, tree),
                None,
                "incorrect overwrite of sapling tree: trees must be reverted then inserted",
            );
        }

        // Store the root.
        assert_eq!(
            self.sapling_anchors_by_height.insert(height, anchor),
            None,
            "incorrect overwrite of sapling anchor: anchors must be reverted then inserted",
        );

        // Multiple inserts are expected here,
        // because the anchors only change if a block has shielded transactions.
        self.sapling_anchors.insert(anchor);
    }

    /// Removes the Sapling tree and anchor indexes at `height`.
    ///
    /// `height` can be at two different [`RevertPosition`]s in the chain:
    ///
    /// - a tip block above a chain fork—only the tree and anchor at that height are removed, or
    /// - a root block—all trees and anchors at and below that height are removed, including
    ///   temporary finalized tip trees.
    ///
    ///   # Panics
    ///
    ///  - If the anchor being removed is not present.
    ///  - If there is no tree at `height`.
    fn remove_sapling_tree_and_anchor(&mut self, position: RevertPosition, height: Height) {
        let (removed_heights, highest_removed_tree) = if position == RevertPosition::Root {
            (
                // Remove all trees and anchors at or below the removed block.
                // This makes sure the temporary trees from finalized tip forks are removed.
                self.sapling_anchors_by_height
                    .keys()
                    .cloned()
                    .filter(|index_height| *index_height <= height)
                    .collect(),
                // Cache the highest (rightmost) tree before its removal.
                self.sapling_tree(height.into()),
            )
        } else {
            // Just remove the reverted tip trees and anchors.
            // We don't need to cache the highest (rightmost) tree.
            (vec![height], None)
        };

        for height in &removed_heights {
            let anchor = self
                .sapling_anchors_by_height
                .remove(height)
                .expect("Sapling anchor must be present if block was added to chain");

            self.sapling_trees_by_height.remove(height);

            trace!(?height, ?position, ?anchor, "removing sapling tree");

            // Multiple removals are expected here,
            // because the anchors only change if a block has shielded transactions.
            assert!(
                self.sapling_anchors.remove(&anchor),
                "Sapling anchor must be present if block was added to chain"
            );
        }

        // # Invariant
        //
        // The height following after the removed heights in a non-empty non-finalized state must
        // always have its tree.
        //
        // The loop above can violate the invariant, and if `position` is [`RevertPosition::Root`],
        // it will always violate the invariant. We restore the invariant by storing the highest
        // (rightmost) removed tree just above `height` if there is no tree at that height.
        if !self.is_empty() && height < self.non_finalized_tip_height() {
            let next_height = height
                .next()
                .expect("Zebra should never reach the max height in normal operation.");

            self.sapling_trees_by_height
                .entry(next_height)
                .or_insert_with(|| {
                    highest_removed_tree.expect("There should be a cached removed tree.")
                });
        }
    }

    /// Returns the Orchard note commitment tree of the tip of this [`Chain`],
    /// including all finalized notes, and the non-finalized notes in this chain.
    ///
    /// If the chain is empty, instead returns the tree of the finalized tip,
    /// which was supplied in [`Chain::new()`]
    ///
    /// # Panics
    ///
    /// If this chain has no orchard trees. (This should be impossible.)
    pub fn orchard_note_commitment_tree_for_tip(&self) -> Arc<orchard::tree::NoteCommitmentTree> {
        self.orchard_trees_by_height
            .last_key_value()
            .expect("only called while orchard_trees_by_height is populated")
            .1
            .clone()
    }

    /// Returns the Orchard
    /// [`NoteCommitmentTree`](orchard::tree::NoteCommitmentTree) specified by a
    /// [`HashOrHeight`], if it exists in the non-finalized [`Chain`].
    pub fn orchard_tree(
        &self,
        hash_or_height: HashOrHeight,
    ) -> Option<Arc<orchard::tree::NoteCommitmentTree>> {
        let height =
            hash_or_height.height_or_else(|hash| self.height_by_hash.get(&hash).cloned())?;

        self.orchard_trees_by_height
            .range(..=height)
            .next_back()
            .map(|(_height, tree)| tree.clone())
    }

    /// Returns the Orchard [`NoteCommitmentSubtree`] that was completed at a block with
    /// [`HashOrHeight`], if it exists in the non-finalized [`Chain`].
    ///
    /// # Concurrency
    ///
    /// This method should not be used to get subtrees in concurrent code by height,
    /// because the same heights in different chain forks can have different subtrees.
    pub fn orchard_subtree(
        &self,
        hash_or_height: HashOrHeight,
    ) -> Option<NoteCommitmentSubtree<orchard::tree::Node>> {
        let height =
            hash_or_height.height_or_else(|hash| self.height_by_hash.get(&hash).cloned())?;

        self.orchard_subtrees
            .iter()
            .find(|(_index, subtree)| subtree.end_height == height)
            .map(|(index, subtree)| subtree.with_index(*index))
    }

    /// Returns a list of Orchard [`NoteCommitmentSubtree`]s in the provided range.
    ///
    /// Unlike the finalized state and `ReadRequest::OrchardSubtrees`, the returned subtrees
    /// can start after `start_index`. These subtrees are continuous up to the tip.
    ///
    /// There is no API for retrieving single subtrees by index, because it can accidentally be
    /// used to create an inconsistent list of subtrees after concurrent non-finalized and
    /// finalized updates.
    pub fn orchard_subtrees_in_range(
        &self,
        range: impl std::ops::RangeBounds<NoteCommitmentSubtreeIndex>,
    ) -> BTreeMap<NoteCommitmentSubtreeIndex, NoteCommitmentSubtreeData<orchard::tree::Node>> {
        self.orchard_subtrees
            .range(range)
            .map(|(index, subtree)| (*index, *subtree))
            .collect()
    }

    /// Returns the Orchard [`NoteCommitmentSubtree`] if it was completed at the tip height.
    pub fn orchard_subtree_for_tip(&self) -> Option<NoteCommitmentSubtree<orchard::tree::Node>> {
        if !self.is_empty() {
            let tip = self.non_finalized_tip_height();
            self.orchard_subtree(tip.into())
        } else {
            None
        }
    }

    /// Adds the Orchard `tree` to the tree and anchor indexes at `height`.
    ///
    /// `height` can be either:
    ///
    /// - the height of a new block that has just been added to the chain tip, or
    /// - the finalized tip height—the height of the parent of the first block of a new chain.
    ///
    /// Stores only the first tree in each series of identical trees.
    ///
    /// # Panics
    ///
    /// - If there's a tree already stored at `height`.
    /// - If there's an anchor already stored at `height`.
    fn add_orchard_tree_and_anchor(
        &mut self,
        height: Height,
        tree: Arc<orchard::tree::NoteCommitmentTree>,
    ) {
        let prev_tree = (!height.is_min())
            .then(|| self.orchard_tree(height.previous().expect("prev height").into()))
            .flatten();

        // Deref once to `ChainInner` so the disjoint field borrows below can be split.
        let inner: &mut ChainInner = self;
        Self::add_note_commitment_tree_and_anchor(
            "orchard",
            &mut inner.orchard_trees_by_height,
            &mut inner.orchard_anchors_by_height,
            &mut inner.orchard_anchors,
            height,
            tree,
            prev_tree,
        );
    }

    /// Removes the Orchard tree and anchor indexes at `height`.
    ///
    /// `height` can be at two different [`RevertPosition`]s in the chain:
    ///
    /// - a tip block above a chain fork—only the tree and anchor at that height are removed, or
    /// - a root block—all trees and anchors at and below that height are removed, including
    ///   temporary finalized tip trees.
    ///
    ///   # Panics
    ///
    ///  - If the anchor being removed is not present.
    ///  - If there is no tree at `height`.
    fn remove_orchard_tree_and_anchor(&mut self, position: RevertPosition, height: Height) {
        // Cache the highest (rightmost) tree before its removal, to restore the invariant below.
        let highest_removed_tree = (position == RevertPosition::Root)
            .then(|| self.orchard_tree(height.into()))
            .flatten();
        let non_finalized_tip_height = (!self.is_empty()).then(|| self.non_finalized_tip_height());

        let inner: &mut ChainInner = self;
        Self::remove_note_commitment_tree_and_anchor(
            "orchard",
            &mut inner.orchard_trees_by_height,
            &mut inner.orchard_anchors_by_height,
            &mut inner.orchard_anchors,
            position,
            height,
            highest_removed_tree,
            non_finalized_tip_height,
        );
    }

    /// Shared implementation of `add_{orchard,ironwood}_tree_and_anchor`.
    ///
    /// Ironwood reuses the Orchard note commitment tree and root types, so the two pools index into
    /// identically-typed maps; only the target fields and the `pool` log/panic label differ.
    /// `prev_tree` is the tree at the previous height (`None` at the minimum height).
    fn add_note_commitment_tree_and_anchor(
        pool: &'static str,
        trees_by_height: &mut BTreeMap<Height, Arc<orchard::tree::NoteCommitmentTree>>,
        anchors_by_height: &mut BTreeMap<Height, orchard::tree::Root>,
        anchors: &mut MultiSet<orchard::tree::Root>,
        height: Height,
        tree: Arc<orchard::tree::NoteCommitmentTree>,
        prev_tree: Option<Arc<orchard::tree::NoteCommitmentTree>>,
    ) {
        // Having updated all the note commitment trees and nullifier sets in this block, the roots
        // of the note commitment trees as of the last transaction are the anchor treestates of this
        // block. Use the previously cached root which was calculated in parallel.
        let anchor = tree.root();
        trace!(?height, ?anchor, pool, "adding note commitment tree");

        // Add the new tree only if it differs from the previous one, or there's no previous tree.
        if height.is_min() || prev_tree.is_none_or(|prev_tree| prev_tree != tree) {
            assert_eq!(
                trees_by_height.insert(height, tree),
                None,
                "incorrect overwrite of {pool} tree: trees must be reverted then inserted",
            );
        }

        // Store the root.
        assert_eq!(
            anchors_by_height.insert(height, anchor),
            None,
            "incorrect overwrite of {pool} anchor: anchors must be reverted then inserted",
        );

        // Multiple inserts are expected here,
        // because the anchors only change if a block has shielded transactions.
        anchors.insert(anchor);
    }

    /// Shared implementation of `remove_{orchard,ironwood}_tree_and_anchor`.
    ///
    /// `highest_removed_tree` is the tree at `height` cached before removal (only needed for
    /// [`RevertPosition::Root`]); `non_finalized_tip_height` is `None` when the chain is empty.
    #[allow(clippy::too_many_arguments)]
    fn remove_note_commitment_tree_and_anchor(
        pool: &'static str,
        trees_by_height: &mut BTreeMap<Height, Arc<orchard::tree::NoteCommitmentTree>>,
        anchors_by_height: &mut BTreeMap<Height, orchard::tree::Root>,
        anchors: &mut MultiSet<orchard::tree::Root>,
        position: RevertPosition,
        height: Height,
        highest_removed_tree: Option<Arc<orchard::tree::NoteCommitmentTree>>,
        non_finalized_tip_height: Option<Height>,
    ) {
        let removed_heights: Vec<Height> = if position == RevertPosition::Root {
            // Remove all trees and anchors at or below the removed block.
            // This makes sure the temporary trees from finalized tip forks are removed.
            anchors_by_height
                .keys()
                .cloned()
                .filter(|index_height| *index_height <= height)
                .collect()
        } else {
            // Just remove the reverted tip trees and anchors.
            vec![height]
        };

        for height in &removed_heights {
            let anchor = anchors_by_height.remove(height).unwrap_or_else(|| {
                panic!("{pool} anchor must be present if block was added to chain")
            });

            trees_by_height.remove(height);

            trace!(
                ?height,
                ?position,
                ?anchor,
                pool,
                "removing note commitment tree"
            );

            // Multiple removals are expected here,
            // because the anchors only change if a block has shielded transactions.
            assert!(
                anchors.remove(&anchor),
                "{pool} anchor must be present if block was added to chain"
            );
        }

        // # Invariant
        //
        // The height following after the removed heights in a non-empty non-finalized state must
        // always have its tree.
        //
        // The loop above can violate the invariant, and if `position` is [`RevertPosition::Root`],
        // it will always violate the invariant. We restore the invariant by storing the highest
        // (rightmost) removed tree just above `height` if there is no tree at that height.
        if let Some(non_finalized_tip_height) = non_finalized_tip_height {
            if height < non_finalized_tip_height {
                let next_height = height
                    .next()
                    .expect("Zebra should never reach the max height in normal operation.");

                trees_by_height.entry(next_height).or_insert_with(|| {
                    highest_removed_tree.expect("There should be a cached removed tree.")
                });
            }
        }
    }

    // Ironwood note commitment tree methods (NU6.3).
    //
    // Ironwood reuses the Orchard note commitment tree type, but maintains its own tree/anchor/
    // subtree indexes. These mirror the Orchard methods above.

    /// Returns the Ironwood note commitment tree of the tip of this [`Chain`].
    ///
    /// # Panics
    ///
    /// If this chain has no ironwood trees. (This should be impossible.)
    pub fn ironwood_note_commitment_tree_for_tip(&self) -> Arc<orchard::tree::NoteCommitmentTree> {
        self.ironwood_trees_by_height
            .last_key_value()
            .expect("only called while ironwood_trees_by_height is populated")
            .1
            .clone()
    }

    /// Returns the Ironwood [`NoteCommitmentTree`](orchard::tree::NoteCommitmentTree) specified by
    /// a [`HashOrHeight`], if it exists in the non-finalized [`Chain`].
    pub fn ironwood_tree(
        &self,
        hash_or_height: HashOrHeight,
    ) -> Option<Arc<orchard::tree::NoteCommitmentTree>> {
        let height =
            hash_or_height.height_or_else(|hash| self.height_by_hash.get(&hash).cloned())?;

        self.ironwood_trees_by_height
            .range(..=height)
            .next_back()
            .map(|(_height, tree)| tree.clone())
    }

    /// Returns the Ironwood [`NoteCommitmentSubtree`] that was completed at a block with
    /// [`HashOrHeight`], if it exists in the non-finalized [`Chain`].
    pub fn ironwood_subtree(
        &self,
        hash_or_height: HashOrHeight,
    ) -> Option<NoteCommitmentSubtree<orchard::tree::Node>> {
        let height =
            hash_or_height.height_or_else(|hash| self.height_by_hash.get(&hash).cloned())?;

        self.ironwood_subtrees
            .iter()
            .find(|(_index, subtree)| subtree.end_height == height)
            .map(|(index, subtree)| subtree.with_index(*index))
    }

    /// Returns a list of Ironwood [`NoteCommitmentSubtree`]s in the provided range.
    pub fn ironwood_subtrees_in_range(
        &self,
        range: impl std::ops::RangeBounds<NoteCommitmentSubtreeIndex>,
    ) -> BTreeMap<NoteCommitmentSubtreeIndex, NoteCommitmentSubtreeData<orchard::tree::Node>> {
        self.ironwood_subtrees
            .range(range)
            .map(|(index, subtree)| (*index, *subtree))
            .collect()
    }

    /// Returns the Ironwood [`NoteCommitmentSubtree`] if it was completed at the tip height.
    pub fn ironwood_subtree_for_tip(&self) -> Option<NoteCommitmentSubtree<orchard::tree::Node>> {
        if !self.is_empty() {
            let tip = self.non_finalized_tip_height();
            self.ironwood_subtree(tip.into())
        } else {
            None
        }
    }

    /// Adds the Ironwood `tree` to the tree and anchor indexes at `height`.
    ///
    /// See [`Chain::add_orchard_tree_and_anchor`] for the height semantics and invariants.
    fn add_ironwood_tree_and_anchor(
        &mut self,
        height: Height,
        tree: Arc<orchard::tree::NoteCommitmentTree>,
    ) {
        let prev_tree = (!height.is_min())
            .then(|| self.ironwood_tree(height.previous().expect("prev height").into()))
            .flatten();

        let inner: &mut ChainInner = self;
        Self::add_note_commitment_tree_and_anchor(
            "ironwood",
            &mut inner.ironwood_trees_by_height,
            &mut inner.ironwood_anchors_by_height,
            &mut inner.ironwood_anchors,
            height,
            tree,
            prev_tree,
        );
    }

    /// Removes the Ironwood tree and anchor indexes at `height`.
    ///
    /// See [`Chain::remove_orchard_tree_and_anchor`] for the revert-position semantics and invariants.
    fn remove_ironwood_tree_and_anchor(&mut self, position: RevertPosition, height: Height) {
        let highest_removed_tree = (position == RevertPosition::Root)
            .then(|| self.ironwood_tree(height.into()))
            .flatten();
        let non_finalized_tip_height = (!self.is_empty()).then(|| self.non_finalized_tip_height());

        let inner: &mut ChainInner = self;
        Self::remove_note_commitment_tree_and_anchor(
            "ironwood",
            &mut inner.ironwood_trees_by_height,
            &mut inner.ironwood_anchors_by_height,
            &mut inner.ironwood_anchors,
            position,
            height,
            highest_removed_tree,
            non_finalized_tip_height,
        );
    }

    /// Returns the History tree of the tip of this [`Chain`],
    /// including all finalized blocks, and the non-finalized blocks below the chain tip.
    ///
    /// If the chain is empty, instead returns the tree of the finalized tip,
    /// which was supplied in [`Chain::new()`]
    ///
    /// # Panics
    ///
    /// If this chain has no history trees. (This should be impossible.)
    pub fn history_block_commitment_tree(&self) -> Arc<HistoryTree> {
        self.history_trees_by_height
            .last_key_value()
            .expect("only called while history_trees_by_height is populated")
            .1
            .clone()
    }

    /// Returns the [`HistoryTree`] specified by a [`HashOrHeight`], if it
    /// exists in the non-finalized [`Chain`].
    pub fn history_tree(&self, hash_or_height: HashOrHeight) -> Option<Arc<HistoryTree>> {
        let height =
            hash_or_height.height_or_else(|hash| self.height_by_hash.get(&hash).cloned())?;

        self.history_trees_by_height.get(&height).cloned()
    }

    /// Add the History `tree` to the history tree index at `height`.
    ///
    /// `height` can be either:
    /// - the height of a new block that has just been added to the chain tip, or
    /// - the finalized tip height: the height of the parent of the first block of a new chain.
    fn add_history_tree(&mut self, height: Height, tree: Arc<HistoryTree>) {
        // The history tree commits to all the blocks before this block.
        //
        // Use the previously cached root which was calculated in parallel.
        trace!(?height, "adding history tree");

        assert_eq!(
            self.history_trees_by_height.insert(height, tree),
            None,
            "incorrect overwrite of history tree: trees must be reverted then inserted",
        );
    }

    /// Remove the History tree index at `height`.
    ///
    /// `height` can be at two different [`RevertPosition`]s in the chain:
    /// - a tip block above a chain fork: only that height is removed, or
    /// - a root block: all trees below that height are removed,
    ///   including temporary finalized tip trees.
    fn remove_history_tree(&mut self, position: RevertPosition, height: Height) {
        trace!(?height, ?position, "removing history tree");

        if position == RevertPosition::Root {
            // Remove all trees at or below the reverted root block.
            // This makes sure the temporary trees from finalized tip forks are removed.
            self.history_trees_by_height
                .retain(|index_height, _tree| *index_height > height);
        } else {
            // Just remove the reverted tip tree.
            self.history_trees_by_height
                .remove(&height)
                .expect("History tree must be present if block was added to chain");
        }
    }

    fn treestate(&self, hash_or_height: HashOrHeight) -> Option<Treestate> {
        let sprout_tree = self.sprout_tree(hash_or_height)?;
        let sapling_tree = self.sapling_tree(hash_or_height)?;
        let orchard_tree = self.orchard_tree(hash_or_height)?;
        let ironwood_tree = self.ironwood_tree(hash_or_height)?;
        let history_tree = self.history_tree(hash_or_height)?;
        let sapling_subtree = self.sapling_subtree(hash_or_height);
        let orchard_subtree = self.orchard_subtree(hash_or_height);
        let ironwood_subtree = self.ironwood_subtree(hash_or_height);

        Some(Treestate::new(
            NoteCommitmentTrees {
                sprout: sprout_tree,
                sapling: sapling_tree,
                sapling_subtree,
                orchard: orchard_tree,
                orchard_subtree,
                ironwood: ironwood_tree,
                ironwood_subtree,
            },
            history_tree,
        ))
    }

    /// Returns the block hash of the tip block.
    pub fn non_finalized_tip_hash(&self) -> block::Hash {
        self.blocks
            .values()
            .next_back()
            .expect("only called while blocks is populated")
            .hash
    }

    /// Returns the non-finalized root block hash and height.
    #[allow(dead_code)]
    pub fn non_finalized_root(&self) -> (block::Hash, block::Height) {
        (
            self.non_finalized_root_hash(),
            self.non_finalized_root_height(),
        )
    }

    /// Returns the block hash of the non-finalized root block.
    pub fn non_finalized_root_hash(&self) -> block::Hash {
        self.blocks
            .values()
            .next()
            .expect("only called while blocks is populated")
            .hash
    }

    /// Returns the block hash of the `n`th block from the non-finalized root.
    ///
    /// This is the block at `non_finalized_root_height() + n`.
    #[allow(dead_code)]
    pub fn non_finalized_nth_hash(&self, n: usize) -> Option<block::Hash> {
        self.blocks.values().nth(n).map(|block| block.hash)
    }

    /// Replaces the tip block with `block`, which has the same transactions and the same header
    /// apart from the nonce and Equihash solution, like a solved block proposal.
    ///
    /// Only the block hash index, the tip's history tree, the recorded block size and the stored
    /// block depend on those header fields, so this costs a history tree append rather than a
    /// block push. An error leaves the chain unchanged.
    ///
    /// Returns the replaced tip block, so the caller chooses when to free what only that block
    /// holds.
    ///
    /// # Panics
    ///
    /// If [`Self::can_rebind_tip()`] is false, or `block` is not at the tip height with the
    /// tip's transactions.
    #[allow(clippy::unwrap_in_result)]
    pub(crate) fn rebind_tip(
        &mut self,
        block: ContextuallyVerifiedBlock,
    ) -> Result<Arc<ContextuallyVerifiedBlock>, ValidateContextError> {
        let height = self.non_finalized_tip_height();
        let previous = self
            .tip_block()
            .expect("only called while the chain has blocks");
        assert_eq!(block.height, height, "rebinding replaces the tip block");
        assert_eq!(
            block.transaction_hashes, previous.transaction_hashes,
            "rebinding keeps the tip's transactions"
        );
        let previous_hash = previous.hash;
        // Proposals skip proof of work, so the solution can change length when it is solved.
        let (previous_size, size) = (solution_size(&previous.block), solution_size(&block.block));

        let mut history_tree = self
            .parent_history_tree()
            .expect("checked by can_rebind_tip");
        let sapling_root = self.sapling_note_commitment_tree_for_tip().root();
        let orchard_root = self.orchard_note_commitment_tree_for_tip().root();
        let ironwood_root = self.ironwood_note_commitment_tree_for_tip().root();
        Arc::make_mut(&mut history_tree)
            .push(
                &self.network,
                block.block.clone(),
                BlockCommitmentTreeRoots {
                    sapling: &sapling_root,
                    orchard: &orchard_root,
                    ironwood: &ironwood_root,
                },
            )
            .map_err(Arc::new)?;

        self.history_trees_by_height.insert(height, history_tree);
        let info = self
            .block_info_by_height
            .get_mut(&height)
            .expect("every block in the chain has block info");
        *info = BlockInfo::new(*info.value_pools(), info.size() + size - previous_size);
        self.height_by_hash.remove(&previous_hash);
        self.height_by_hash.insert(block.hash, height);
        let replaced = self
            .blocks
            .insert(height, Arc::new(block))
            .expect("the tip block was read above");

        Ok(replaced)
    }

    /// Returns `true` if the tip block can be rebound: the chain holds the history tree of the
    /// tip's parent, which finalizing the parent removes.
    pub(crate) fn can_rebind_tip(&self) -> bool {
        !self.is_empty() && self.parent_history_tree().is_some()
    }

    /// Returns the history tree of the tip block's parent, if the chain still holds it.
    fn parent_history_tree(&self) -> Option<Arc<HistoryTree>> {
        let parent_height = self.non_finalized_tip_height().previous().ok()?;
        self.history_trees_by_height.get(&parent_height).cloned()
    }

    /// Remove the highest height block of the non-finalized portion of a chain.
    fn pop_tip(&mut self) {
        let block_height = self.non_finalized_tip_height();

        let block = self
            .blocks
            .remove(&block_height)
            .expect("only called while blocks is populated");
        self.index_entries_by_height.remove(&block_height);

        // If the popped block completed a Sapling or Orchard subtree, remove the corresponding
        // subtree from this chain too. Subtrees are inserted by `push` keyed by the highest subtree
        // index, so the last entry's `end_height` matches the popped block iff a subtree was
        // completed at that height.
        if self
            .sapling_subtrees
            .last_key_value()
            .is_some_and(|(_, subtree)| subtree.end_height == block_height)
        {
            self.sapling_subtrees.pop_last();
        }
        if self
            .orchard_subtrees
            .last_key_value()
            .is_some_and(|(_, subtree)| subtree.end_height == block_height)
        {
            self.orchard_subtrees.pop_last();
        }
        if self
            .ironwood_subtrees
            .last_key_value()
            .is_some_and(|(_, subtree)| subtree.end_height == block_height)
        {
            self.ironwood_subtrees.pop_last();
        }

        assert!(
            !self.blocks.is_empty(),
            "Non-finalized chains must have at least one block to be valid"
        );

        self.revert_chain_with(block.as_ref(), RevertPosition::Tip);
    }

    /// Return the non-finalized tip height for this chain.
    ///
    /// # Panics
    ///
    /// Panics if called while the chain is empty,
    /// or while the chain is updating its internal state with the first block.
    pub fn non_finalized_tip_height(&self) -> block::Height {
        self.max_block_height()
            .expect("only called while blocks is populated")
    }

    /// Return the non-finalized tip height for this chain,
    /// or `None` if `self.blocks` is empty.
    fn max_block_height(&self) -> Option<block::Height> {
        self.blocks.keys().next_back().cloned()
    }

    /// Return the non-finalized tip block for this chain,
    /// or `None` if `self.blocks` is empty.
    pub fn tip_block(&self) -> Option<&ContextuallyVerifiedBlock> {
        self.blocks.values().next_back().map(Arc::as_ref)
    }

    /// Returns true if the non-finalized part of this chain is empty.
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Returns the non-finalized length of this chain.
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    /// Returns the number of blocks, transactions, transparent outputs and spends, and
    /// nullifiers in this chain.
    pub(crate) fn index_entry_count(&self) -> usize {
        self.blocks
            .values()
            .map(|block| self.block_index_entry_count(block))
            .sum()
    }

    /// Returns the index entries that `block` adds to this chain, counting the block itself.
    ///
    /// Chains that contain the same block share these entries.
    pub(crate) fn block_index_entry_count(&self, block: &ContextuallyVerifiedBlock) -> usize {
        1 + block.new_outputs.len()
            + self
                .index_entries_by_height
                .get(&block.height)
                .copied()
                .unwrap_or_default()
    }

    /// Records that this chain is about to remove the transaction, spend, and nullifier entries
    /// of the block at `height` separately from other chains.
    pub(crate) fn detach_index_entries_at(&mut self, height: Height) {
        let entries = self
            .index_entries_by_height
            .get(&height)
            .copied()
            .unwrap_or_default();
        *self
            .detached_index_entries
            .entry(self.non_finalized_tip_height())
            .or_default() += entries;
        self.index_removals_since_rebuild += entries;
    }

    /// Returns an estimate of the transaction, spend, and nullifier entries this chain doesn't
    /// share with other chains.
    ///
    /// A chain can't hold more unshared entries than it has.
    pub(crate) fn detached_index_entry_count(&self) -> usize {
        self.detached_index_entries
            .values()
            .sum::<usize>()
            .min(self.shared_map_entry_count())
    }

    /// Returns the height of the highest block that this chain and `other` share, if they share
    /// their root block.
    fn common_tip_height(&self, other: &Chain) -> Option<Height> {
        self.blocks
            .iter()
            .zip(other.blocks.iter())
            .take_while(|((height, block), (other_height, other_block))| {
                height == other_height && block.hash == other_block.hash
            })
            .last()
            .map(|((height, _), _)| *height)
    }

    /// Returns the transaction, spend, and nullifier entries in the blocks above `height`.
    fn index_entries_above(&self, height: Height) -> usize {
        self.index_entries_by_height
            .range((Bound::Excluded(height), Bound::Unbounded))
            .map(|(_, entries)| entries)
            .sum()
    }

    /// Returns the transaction, spend, and nullifier entries in the blocks that this chain and
    /// `other` don't share, or `None` if they don't share their root block.
    pub(crate) fn divergent_index_entries(&self, other: &Chain) -> Option<usize> {
        let common_tip = self.common_tip_height(other)?;
        Some(self.index_entries_above(common_tip) + other.index_entries_above(common_tip))
    }

    /// Rebuilds this chain's transaction, spend, and nullifier maps from `other`'s, so they share
    /// the entries of the blocks the chains have in common.
    ///
    /// The maps keep the same contents. Does nothing if the chains don't share their root block.
    pub(crate) fn share_indexes_with(&mut self, other: &Chain) {
        let Some(common_tip) = self.common_tip_height(other) else {
            return;
        };
        let above = (Bound::Excluded(common_tip), Bound::Unbounded);
        let other_blocks: Vec<_> = other.blocks.range(above).map(|(_, block)| block).collect();
        let own_blocks: Vec<_> = self.blocks.range(above).map(|(_, block)| block).collect();
        let transactions = |blocks: &[&Arc<ContextuallyVerifiedBlock>]| -> Vec<Arc<Transaction>> {
            blocks
                .iter()
                .flat_map(|block| block.block.transactions.iter().cloned())
                .collect()
        };
        let (other_transactions, own_transactions) =
            (transactions(&other_blocks), transactions(&own_blocks));

        let tx_loc_by_hash = rebase_map(
            &other.tx_loc_by_hash,
            &self.tx_loc_by_hash,
            other_blocks
                .iter()
                .flat_map(|block| block.transaction_hashes.iter().copied()),
            own_blocks
                .iter()
                .flat_map(|block| block.transaction_hashes.iter().copied()),
        );
        let spent_utxos = rebase_map(
            &other.spent_utxos,
            &self.spent_utxos,
            other_transactions
                .iter()
                .flat_map(|tx| tx.spent_outpoints()),
            own_transactions.iter().flat_map(|tx| tx.spent_outpoints()),
        );
        let sprout_nullifiers = rebase_map(
            &other.sprout_nullifiers,
            &self.sprout_nullifiers,
            other_transactions
                .iter()
                .flat_map(|tx| tx.sprout_nullifiers()),
            own_transactions
                .iter()
                .flat_map(|tx| tx.sprout_nullifiers()),
        );
        let sapling_nullifiers = rebase_map(
            &other.sapling_nullifiers,
            &self.sapling_nullifiers,
            other_transactions
                .iter()
                .flat_map(|tx| tx.sapling_nullifiers()),
            own_transactions
                .iter()
                .flat_map(|tx| tx.sapling_nullifiers()),
        );
        let orchard_nullifiers = rebase_map(
            &other.orchard_nullifiers,
            &self.orchard_nullifiers,
            other_transactions
                .iter()
                .flat_map(|tx| tx.orchard_nullifiers()),
            own_transactions
                .iter()
                .flat_map(|tx| tx.orchard_nullifiers()),
        );
        let ironwood_nullifiers = rebase_map(
            &other.ironwood_nullifiers,
            &self.ironwood_nullifiers,
            other_transactions
                .iter()
                .flat_map(|tx| tx.ironwood_nullifiers()),
            own_transactions
                .iter()
                .flat_map(|tx| tx.ironwood_nullifiers()),
        );

        self.tx_loc_by_hash = tx_loc_by_hash;
        self.spent_utxos = spent_utxos;
        self.sprout_nullifiers = sprout_nullifiers;
        self.sapling_nullifiers = sapling_nullifiers;
        self.orchard_nullifiers = orchard_nullifiers;
        self.ironwood_nullifiers = ironwood_nullifiers;

        // The installed maps keep the copies `other` detached even if `other` is evicted, so this
        // chain counts them too. Removing `other`'s blocks also copied the paths to their
        // entries, and this chain's own entries above the common tip are now only in its maps.
        // Other chains that contain those blocks may hold their own copies, so they are counted
        // for each chain.
        let tip_height = self
            .non_finalized_tip_height()
            .max(other.non_finalized_tip_height());
        self.detached_index_entries = other.detached_index_entries.clone();
        *self.detached_index_entries.entry(tip_height).or_default() +=
            other.index_entries_above(common_tip) + self.index_entries_above(common_tip);
        self.index_removals_since_rebuild = 0;
    }

    /// Returns the number of entries in the transaction, spend, and nullifier indexes.
    fn shared_map_entry_count(&self) -> usize {
        self.tx_loc_by_hash.len()
            + self.spent_utxos.len()
            + self.sprout_nullifiers.len()
            + self.sapling_nullifiers.len()
            + self.orchard_nullifiers.len()
            + self.ironwood_nullifiers.len()
    }

    /// Returns the unspent transaction outputs (UTXOs) in this non-finalized chain.
    ///
    /// Callers should also check the finalized state for available UTXOs.
    /// If UTXOs remain unspent when a block is finalized, they are stored in the finalized state,
    /// and removed from the relevant chain(s).
    #[cfg(test)]
    pub fn unspent_utxos(&self) -> HashMap<transparent::OutPoint, transparent::OrderedUtxo> {
        self.blocks
            .values()
            .flat_map(|block| block.new_outputs.iter())
            .filter(|(outpoint, _)| self.created_ordered_utxo(outpoint).is_some())
            .filter(|(outpoint, _)| !self.spent_utxos.contains_key(*outpoint))
            .map(|(outpoint, utxo)| (*outpoint, utxo.as_ref().clone()))
            .collect()
    }

    /// Returns the output created by this chain at `outpoint`, including outputs that this chain
    /// already spends.
    ///
    /// Outputs stay in the block that created them, which every chain containing the block
    /// shares, so the chain doesn't keep its own copy of each output.
    pub(crate) fn created_ordered_utxo(
        &self,
        outpoint: &transparent::OutPoint,
    ) -> Option<&Arc<transparent::OrderedUtxo>> {
        let location = self.tx_loc_by_hash.get(&outpoint.hash)?;
        let block = self.blocks.get(&location.height)?;

        // `new_outputs` can also contain unrelated outputs, which are ignored. Post-quantum
        // outputs follow the legacy outputs.
        let output_count = block.block.transactions[location.index.as_usize()]
            .transparent_bundle()
            .map_or(0, |bundle| bundle.vout().len() + bundle.pq_outputs().len());
        if usize::try_from(outpoint.index).ok()? >= output_count {
            return None;
        }

        block.new_outputs.get(outpoint)
    }

    /// Returns the [`transparent::Utxo`] pointed to by the given
    /// [`transparent::OutPoint`] if it was created by this chain.
    ///
    /// UTXOs are returned regardless of whether they have been spent.
    pub fn created_utxo(&self, outpoint: &transparent::OutPoint) -> Option<transparent::Utxo> {
        self.created_ordered_utxo(outpoint)
            .map(|utxo| utxo.utxo.clone())
    }

    /// Returns the [`Hash`](transaction::Hash) of the transaction that spent an output at
    /// the provided [`transparent::OutPoint`] or revealed the provided nullifier, if it exists
    /// and is spent or revealed by this chain.
    #[cfg(feature = "indexer")]
    pub fn spending_transaction_hash(&self, spend: &Spend) -> Option<transaction::Hash> {
        match spend {
            Spend::OutPoint(outpoint) => self.spent_utxos.get(outpoint),
            Spend::Sprout(nullifier) => self.sprout_nullifiers.get(nullifier),
            Spend::Sapling(nullifier) => self.sapling_nullifiers.get(nullifier),
            Spend::Orchard(nullifier) => self.orchard_nullifiers.get(nullifier),
            Spend::Ironwood(nullifier) => self.ironwood_nullifiers.get(nullifier),
        }
        .cloned()
    }

    // Address and PQ key index queries

    /// Returns the transparent transfers of `keys` in the blocks of this chain at `heights`, in
    /// chain order. The keys are addresses or PQ locks.
    fn transfers<'a, K: TransferKey>(
        &'a self,
        keys: &'a HashSet<K>,
        heights: impl RangeBounds<Height>,
    ) -> impl Iterator<Item = &'a AddressBlockTransfers> + 'a {
        self.transparent_transfers_by_height
            .range(heights)
            .flat_map(move |(_height, transfers)| transfers.for_keys(keys))
    }

    /// Returns a tuple of the transparent balance change and the total received funds for
    /// `addresses` in this non-finalized chain.
    ///
    /// If the balance doesn't change for any of the addresses, returns zero.
    ///
    /// # Correctness
    ///
    /// Callers should apply this balance change to the finalized state balance for `addresses`.
    ///
    /// The total balance will only be correct if this partial chain matches the finalized state.
    /// Specifically, the root of this partial chain must be a child block of the finalized tip.
    pub fn partial_transparent_balance_change(
        &self,
        addresses: &HashSet<transparent::Address>,
    ) -> (Amount<NegativeAllowed>, u64) {
        self.partial_transparent_balance_change_from(addresses, self.non_finalized_root_height())
    }

    /// Returns the transparent balance change and the total received funds for `addresses` in
    /// the blocks of this chain at `min_height` and above.
    ///
    /// Readers use this when the finalized state already contains the blocks below `min_height`,
    /// so they are counted once.
    pub(crate) fn partial_transparent_balance_change_from(
        &self,
        addresses: &HashSet<transparent::Address>,
        min_height: Height,
    ) -> (Amount<NegativeAllowed>, u64) {
        self.balance_change_from(addresses, min_height)
    }

    /// Returns the balance change and the total received funds for the PQ coins locked to `keys`
    /// in the blocks of this chain at `min_height` and above.
    ///
    /// # Correctness
    ///
    /// Callers should apply this change to the finalized balance of `keys`, under the same
    /// conditions as [`Self::partial_transparent_balance_change_from`].
    pub(crate) fn partial_pq_balance_change_from(
        &self,
        keys: &HashSet<transparent::PqLock>,
        min_height: Height,
    ) -> (Amount<NegativeAllowed>, u64) {
        self.balance_change_from(keys, min_height)
    }

    /// Returns the balance change and the total received funds for `keys` in the blocks of this
    /// chain at `min_height` and above.
    fn balance_change_from<K: TransferKey>(
        &self,
        keys: &HashSet<K>,
        min_height: Height,
    ) -> (Amount<NegativeAllowed>, u64) {
        // Sum in i128, so partial sums can't overflow before the total is checked.
        let (balance, received) = self.transfers(keys, min_height..).fold(
            (0i128, 0u64),
            |(balance, received), transfers| {
                (
                    balance + i128::from(transfers.balance().zatoshis()),
                    // Saturate like the finalized path (#10556).
                    received.saturating_add(transfers.received()),
                )
            },
        );

        (
            Amount::try_from(balance).expect("unexpected amount overflow"),
            received,
        )
    }

    /// Returns the transparent UTXO changes for `addresses` in this non-finalized chain:
    /// - the UTXOs created by this chain in `query_height_range` that it doesn't spend,
    ///   at most `max_entries` of them, the first in chain order, and
    /// - the outputs this chain spends.
    ///
    /// If the UTXOs don't change for any of the addresses, returns empty lists.
    ///
    /// # Correctness
    ///
    /// Callers should apply these non-finalized UTXO changes to the finalized state UTXOs.
    ///
    /// The UTXOs will only be correct if the non-finalized chain matches or overlaps with
    /// the finalized state.
    ///
    /// Specifically, a block in the partial chain must be a child block of the finalized tip.
    /// (But the child block does not have to be the partial chain root.)
    ///
    /// Combining these UTXOs with finalized UTXOs, removing the spent outputs, and keeping the
    /// first `max_entries` gives the same result as using all the created UTXOs: the unspent
    /// UTXOs this method leaves out are all after the ones it returns.
    pub fn partial_transparent_utxo_changes(
        &self,
        addresses: &HashSet<transparent::Address>,
        query_height_range: &RangeInclusive<Height>,
        max_entries: Option<usize>,
    ) -> (
        BTreeMap<OutputLocation, transparent::Output>,
        BTreeSet<OutputLocation>,
    ) {
        let (created_utxos, spent_utxos) =
            self.utxo_changes(addresses, query_height_range, max_entries);
        let created_utxos = created_utxos
            .into_iter()
            .map(|(out_loc, utxo)| (out_loc, utxo.utxo.output.clone()))
            .collect();

        (created_utxos, spent_utxos)
    }

    /// Returns the UTXO changes for the PQ coins locked to `keys` in this non-finalized chain:
    /// - the PQ coins created by this chain in `query_height_range` that it doesn't spend,
    ///   at most `max_entries` of them, the first in chain order, and
    /// - the PQ coins this chain spends.
    ///
    /// # Correctness
    ///
    /// Callers should apply these changes to the finalized state UTXOs, under the same
    /// conditions as [`Self::partial_transparent_utxo_changes`].
    pub fn partial_pq_utxo_changes(
        &self,
        keys: &HashSet<transparent::PqLock>,
        query_height_range: &RangeInclusive<Height>,
        max_entries: Option<usize>,
    ) -> (
        BTreeMap<OutputLocation, transparent::PqOutput>,
        BTreeSet<OutputLocation>,
    ) {
        let (created_utxos, spent_utxos) = self.utxo_changes(keys, query_height_range, max_entries);
        let created_utxos = created_utxos
            .into_iter()
            .map(|(out_loc, utxo)| {
                let output = utxo
                    .utxo
                    .pq_output()
                    .expect("the PQ key index only holds PQ coins");
                (out_loc, output)
            })
            .collect();

        (created_utxos, spent_utxos)
    }

    /// Returns the UTXOs created by this chain for `keys` in `query_height_range` that it
    /// doesn't spend, at most `max_entries` of them, the first in chain order, and the outputs
    /// of `keys` this chain spends.
    fn utxo_changes<'a, K: TransferKey>(
        &'a self,
        keys: &'a HashSet<K>,
        query_height_range: &RangeInclusive<Height>,
        max_entries: Option<usize>,
    ) -> (
        BTreeMap<OutputLocation, &'a Arc<transparent::OrderedUtxo>>,
        BTreeSet<OutputLocation>,
    ) {
        let spent_utxos: BTreeSet<OutputLocation> = self
            .transfers(keys, ..)
            .flat_map(|transfers| transfers.spent())
            .copied()
            .collect();

        // `BTreeMap::range` panics on a range that ends before it starts.
        if query_height_range.is_empty() {
            return (BTreeMap::new(), spent_utxos);
        }

        // Only keep the outputs that can be in the result, so the memory used by this query is
        // bounded by `max_entries`, not by the number of outputs the keys received.
        let mut created_utxos = BTreeMap::new();
        for transfers in self.transfers(keys, query_height_range.clone()) {
            for (out_loc, utxo) in transfers.created() {
                if !spent_utxos.contains(out_loc) {
                    insert_within_limit(&mut created_utxos, *out_loc, utxo, max_entries);
                }
            }
        }

        (created_utxos, spent_utxos)
    }

    /// Returns the number of UTXOs that `addresses` spend in this partial non-finalized chain.
    ///
    /// A limited finalized UTXO query has to over-fetch by this many entries, because any of
    /// the UTXOs it returns can turn out to be spent here.
    pub fn partial_transparent_spent_utxo_count(
        &self,
        addresses: &HashSet<transparent::Address>,
    ) -> usize {
        self.spent_utxo_count(addresses)
    }

    /// Returns the number of PQ coins locked to `keys` that this partial non-finalized chain
    /// spends. See [`Self::partial_transparent_spent_utxo_count`].
    pub fn partial_pq_spent_utxo_count(&self, keys: &HashSet<transparent::PqLock>) -> usize {
        self.spent_utxo_count(keys)
    }

    /// Returns the number of UTXOs of `keys` that this chain spends.
    fn spent_utxo_count<K: TransferKey>(&self, keys: &HashSet<K>) -> usize {
        self.transfers(keys, ..)
            .map(|transfers| transfers.spent().len())
            .sum()
    }

    /// Returns the [`transaction::Hash`]es used by `addresses` to receive or spend funds,
    /// in the non-finalized chain, filtered using the `query_height_range`,
    /// at most `max_entries` of them, the first in chain order.
    ///
    /// If none of the addresses receive or spend funds in this partial chain, returns an empty list.
    ///
    /// # Correctness
    ///
    /// Callers should combine these non-finalized transactions with the finalized state transactions.
    ///
    /// The transaction IDs will only be correct if the non-finalized chain matches or overlaps with
    /// the finalized state.
    ///
    /// Specifically, a block in the partial chain must be a child block of the finalized tip.
    /// (But the child block does not have to be the partial chain root.)
    ///
    /// This condition does not apply if there is only one address.
    /// Since address transactions are only appended by blocks,
    /// and the finalized state query reads them in order,
    /// it is impossible to get inconsistent transactions for a single address.
    pub fn partial_transparent_tx_ids(
        &self,
        addresses: &HashSet<transparent::Address>,
        query_height_range: RangeInclusive<Height>,
        max_entries: Option<usize>,
    ) -> BTreeMap<TransactionLocation, transaction::Hash> {
        self.tx_ids(addresses, query_height_range, max_entries)
    }

    /// Returns the [`transaction::Hash`]es that send to or spend from the PQ coins locked to
    /// `keys` in this non-finalized chain, filtered using the `query_height_range`, at most
    /// `max_entries` of them, the first in chain order.
    ///
    /// # Correctness
    ///
    /// Callers should combine these transactions with the finalized state transactions, under
    /// the same conditions as [`Self::partial_transparent_tx_ids`].
    pub fn partial_pq_tx_ids(
        &self,
        keys: &HashSet<transparent::PqLock>,
        query_height_range: RangeInclusive<Height>,
        max_entries: Option<usize>,
    ) -> BTreeMap<TransactionLocation, transaction::Hash> {
        self.tx_ids(keys, query_height_range, max_entries)
    }

    /// Returns the [`transaction::Hash`]es that send to or spend from `keys` in this chain,
    /// within `query_height_range`, at most `max_entries` of them, the first in chain order.
    fn tx_ids<K: TransferKey>(
        &self,
        keys: &HashSet<K>,
        query_height_range: RangeInclusive<Height>,
        max_entries: Option<usize>,
    ) -> BTreeMap<TransactionLocation, transaction::Hash> {
        // `BTreeMap::range` panics on a range that ends before it starts.
        if query_height_range.is_empty() {
            return BTreeMap::new();
        }

        // Keep the result bounded by `max_entries`, not by the number of transactions the
        // keys have in this chain.
        let mut tx_ids = BTreeMap::new();
        for transfers in self.transfers(keys, query_height_range) {
            for (tx_loc, tx_hash) in transfers.transactions() {
                insert_within_limit(&mut tx_ids, *tx_loc, *tx_hash, max_entries);
            }
        }

        tx_ids
    }

    /// Returns the tip's note commitment trees and subtrees, which a new block's trees extend.
    pub(crate) fn note_commitment_trees_for_tip(&self) -> NoteCommitmentTrees {
        NoteCommitmentTrees {
            sprout: self.sprout_note_commitment_tree_for_tip(),
            sapling: self.sapling_note_commitment_tree_for_tip(),
            sapling_subtree: self.sapling_subtree_for_tip(),
            orchard: self.orchard_note_commitment_tree_for_tip(),
            orchard_subtree: self.orchard_subtree_for_tip(),
            ironwood: self.ironwood_note_commitment_tree_for_tip(),
            ironwood_subtree: self.ironwood_subtree_for_tip(),
        }
    }

    /// Update the chain tip with the `contextually_valid` block,
    /// running note commitment tree updates in parallel with other updates.
    ///
    /// Used to implement `update_chain_tip_with::<ContextuallyVerifiedBlock>`.
    #[instrument(
        skip(self, contextually_valid, precomputed),
        fields(height = ?contextually_valid.height, hash = %contextually_valid.hash)
    )]
    #[allow(clippy::unwrap_in_result)]
    fn update_chain_tip_with_block_parallel(
        &mut self,
        contextually_valid: &ContextuallyVerifiedBlock,
        precomputed: Option<&crate::service::precomputed_trees::PrecomputedTrees>,
    ) -> Result<(), ValidateContextError> {
        let height = contextually_valid.height;

        // Prepare data for parallel execution
        let mut nct = self.note_commitment_trees_for_tip();

        let mut tree_result = None;
        let mut partial_result = None;

        // Run 4 tasks in parallel:
        // - sprout, sapling, and orchard tree updates and root calculations
        // - the rest of the Chain updates
        rayon::in_place_scope_fifo(|scope| {
            // Spawns a separate rayon task for each note commitment tree
            tree_result = Some(
                match precomputed
                    .and_then(|precomputed| precomputed.reuse(&contextually_valid.block, &nct))
                {
                    Some(trees) => {
                        #[cfg(test)]
                        crate::service::precomputed_trees::REUSED_TREES
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

                        nct = trees;
                        Ok(())
                    }
                    None => nct.update_trees_parallel(&contextually_valid.block.clone()),
                },
            );

            scope.spawn_fifo(|_scope| {
                partial_result =
                    Some(self.update_chain_tip_with_block_except_trees(contextually_valid));
            });
        });

        tree_result.expect("scope has already finished")?;
        partial_result.expect("scope has already finished")?;

        // Update the note commitment trees in the chain.
        self.add_sprout_tree_and_anchor(height, nct.sprout);
        self.add_sapling_tree_and_anchor(height, nct.sapling);
        self.add_orchard_tree_and_anchor(height, nct.orchard);
        self.add_ironwood_tree_and_anchor(height, nct.ironwood);

        if let Some(subtree) = nct.sapling_subtree {
            self.sapling_subtrees
                .insert(subtree.index, subtree.into_data());
        }
        if let Some(subtree) = nct.orchard_subtree {
            self.orchard_subtrees
                .insert(subtree.index, subtree.into_data());
        }
        if let Some(subtree) = nct.ironwood_subtree {
            self.ironwood_subtrees
                .insert(subtree.index, subtree.into_data());
        }

        let sapling_root = self.sapling_note_commitment_tree_for_tip().root();
        let orchard_root = self.orchard_note_commitment_tree_for_tip().root();
        let ironwood_root = self.ironwood_note_commitment_tree_for_tip().root();

        // TODO: update the history trees in a rayon thread, if they show up in CPU profiles
        let mut history_tree = self.history_block_commitment_tree();
        let history_tree_mut = Arc::make_mut(&mut history_tree);
        history_tree_mut
            .push(
                &self.network,
                contextually_valid.block.clone(),
                BlockCommitmentTreeRoots {
                    sapling: &sapling_root,
                    orchard: &orchard_root,
                    ironwood: &ironwood_root,
                },
            )
            .map_err(Arc::new)?;

        self.add_history_tree(height, history_tree);

        Ok(())
    }

    /// Update the chain tip with the `contextually_valid` block,
    /// except for the note commitment and history tree updates.
    ///
    /// Used to implement `update_chain_tip_with::<ContextuallyVerifiedBlock>`.
    #[instrument(
        skip(self, contextually_valid),
        fields(height = ?contextually_valid.height, hash = %contextually_valid.hash)
    )]
    #[allow(clippy::unwrap_in_result)]
    fn update_chain_tip_with_block_except_trees(
        &mut self,
        contextually_valid: &ContextuallyVerifiedBlock,
    ) -> Result<(), ValidateContextError> {
        let (block, hash, height, transaction_hashes, chain_value_pool_change) = (
            contextually_valid.block.as_ref(),
            contextually_valid.hash,
            contextually_valid.height,
            &contextually_valid.transaction_hashes,
            &contextually_valid.chain_value_pool_change,
        );

        // add hash to height_by_hash
        let prior_height = self.height_by_hash.insert(hash, height);
        assert!(
            prior_height.is_none(),
            "block heights must be unique within a single chain"
        );

        // add work to partial cumulative work
        let block_work = block
            .header
            .difficulty_threshold
            .to_work()
            .expect("work has already been validated");
        self.partial_cumulative_work += block_work;

        // for each transaction in block
        for (transaction_index, (transaction, transaction_hash)) in block
            .transactions
            .iter()
            .zip(transaction_hashes.iter().cloned())
            .enumerate()
        {
            // Shielded-data updates run before the transparent updates and
            // the `tx_loc_by_hash` insert so that a duplicate transaction
            // (same hash → same nullifiers) is rejected with a clean
            // `Duplicate{Sprout|Sapling|Orchard|Ironwood}Nullifier` error by
            // `add_to_non_finalized_chain_unique` before reaching the
            // defense-in-depth assertions on `tx_loc_by_hash` and
            // `spent_utxos` below.
            {
                #[cfg(not(feature = "indexer"))]
                let transaction_hash = ();

                // Sprout nullifiers
                let sprout_nfs: Vec<_> = transaction.sprout_nullifiers().collect();
                check::nullifier::add_to_non_finalized_chain_unique(
                    &mut self.sprout_nullifiers,
                    sprout_nfs,
                    transaction_hash,
                )?;

                // Sapling nullifiers
                let sapling_nfs: Vec<_> = transaction.sapling_nullifiers().collect();
                check::nullifier::add_to_non_finalized_chain_unique(
                    &mut self.sapling_nullifiers,
                    sapling_nfs,
                    transaction_hash,
                )?;

                // Orchard nullifiers
                let orchard_nfs: Vec<_> = transaction.orchard_nullifiers().collect();
                check::nullifier::add_to_non_finalized_chain_unique(
                    &mut self.orchard_nullifiers,
                    orchard_nfs,
                    transaction_hash,
                )?;

                // Ironwood nullifiers
                let ironwood_nfs: Vec<_> = transaction.ironwood_nullifiers().collect();
                check::nullifier::add_to_non_finalized_chain_unique(
                    &mut self.ironwood_nullifiers,
                    ironwood_nfs,
                    transaction_hash,
                )?;
            }

            // add key `transaction.hash` and value `(height, tx_index)` to `tx_loc_by_hash`
            let transaction_location = TransactionLocation::from_usize(height, transaction_index);
            let prior_pair = self
                .tx_loc_by_hash
                .insert(transaction_hash, transaction_location);
            assert_eq!(
                prior_pair, None,
                "transactions must be unique within a single chain"
            );

            // delete the utxos this consumed
            self.add_spent_outpoints(transaction, &transaction_hash);
        }

        // Index the block's address changes once, for every chain that will contain the block.
        let transfers = BlockTransparentTransfers::new(contextually_valid, &self.network);
        self.transparent_transfers_by_height
            .insert(height, Arc::new(transfers));

        // update the chain value pool balances
        let size = block.zcash_serialized_size();
        self.update_chain_tip_with(&(*chain_value_pool_change, height, size))?;

        Ok(())
    }
}

/// Returns `base` without the `removed` keys, and with the `added` keys and their values in `own`.
///
/// The result shares its other entries with `base`. In tests, it must equal `own`.
fn rebase_map<K, V>(
    base: &imbl::HashMap<K, V>,
    own: &imbl::HashMap<K, V>,
    removed: impl IntoIterator<Item = K>,
    added: impl IntoIterator<Item = K>,
) -> imbl::HashMap<K, V>
where
    K: Clone + Eq + std::hash::Hash + std::fmt::Debug,
    V: Clone + Eq + std::fmt::Debug,
{
    let mut rebased = base.clone();
    for key in removed {
        rebased.remove(&key);
    }
    for key in added {
        let value = own
            .get(&key)
            .expect("a chain indexes the entries of its own blocks")
            .clone();
        rebased.insert(key, value);
    }

    #[cfg(test)]
    assert_eq!(&rebased, own, "rebuilt maps keep their contents");

    rebased
}

/// Inserts `key` and `value` into `map`, then removes its last entry if it has more than
/// `limit` entries.
fn insert_within_limit<K: Ord, V>(
    map: &mut BTreeMap<K, V>,
    key: K,
    value: V,
    limit: Option<usize>,
) {
    map.insert(key, value);

    if limit.is_some_and(|limit| map.len() > limit) {
        map.pop_last();
    }
}

impl Deref for Chain {
    type Target = ChainInner;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for Chain {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

/// The revert position being performed on a chain.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum RevertPosition {
    /// The chain root is being reverted via [`Chain::pop_root`], when a block
    /// is finalized.
    Root,

    /// The chain tip is being reverted via [`Chain::pop_tip`],
    /// when a chain is forked.
    Tip,
}

/// Helper trait to organize inverse operations done on the [`Chain`] type.
///
/// Used to overload update and revert methods, based on the type of the argument,
/// and the position of the removed block in the chain.
///
/// This trait was motivated by the length of the `push`, [`Chain::pop_root`],
/// and [`Chain::pop_tip`] functions, and fear that it would be easy to
/// introduce bugs when updating them, unless the code was reorganized to keep
/// related operations adjacent to each other.
pub(crate) trait UpdateWith<T> {
    /// When `T` is added to the chain tip,
    /// update [`Chain`] cumulative data members to add data that are derived from `T`.
    fn update_chain_tip_with(&mut self, _: &T) -> Result<(), ValidateContextError>;

    /// When `T` is removed from `position` in the chain,
    /// revert [`Chain`] cumulative data members to remove data that are derived from `T`.
    fn revert_chain_with(&mut self, _: &T, position: RevertPosition);
}

impl UpdateWith<ContextuallyVerifiedBlock> for Chain {
    #[instrument(
        skip(self, contextually_valid),
        fields(height = ?contextually_valid.height, hash = %contextually_valid.hash)
    )]
    #[allow(clippy::unwrap_in_result)]
    fn update_chain_tip_with(
        &mut self,
        contextually_valid: &ContextuallyVerifiedBlock,
    ) -> Result<(), ValidateContextError> {
        self.update_chain_tip_with_block_parallel(contextually_valid, None)
    }

    #[instrument(
        skip(self, contextually_valid),
        fields(height = ?contextually_valid.height, hash = %contextually_valid.hash)
    )]
    fn revert_chain_with(
        &mut self,
        contextually_valid: &ContextuallyVerifiedBlock,
        position: RevertPosition,
    ) {
        let (block, hash, height, transaction_hashes, chain_value_pool_change) = (
            contextually_valid.block.as_ref(),
            contextually_valid.hash,
            contextually_valid.height,
            &contextually_valid.transaction_hashes,
            &contextually_valid.chain_value_pool_change,
        );

        // remove the blocks hash from `height_by_hash`
        assert!(
            self.height_by_hash.remove(&hash).is_some(),
            "hash must be present if block was added to chain"
        );

        // remove the block's address changes, which other chains may still share
        assert!(
            self.transparent_transfers_by_height
                .remove(&height)
                .is_some(),
            "address changes must be present if block was added to chain"
        );

        // TODO: move this to a Work or block header UpdateWith.revert...()?
        // remove work from partial_cumulative_work
        let block_work = block
            .header
            .difficulty_threshold
            .to_work()
            .expect("work has already been validated");
        self.partial_cumulative_work -= block_work;

        // for each transaction in block
        for (transaction, transaction_hash) in
            block.transactions.iter().zip(transaction_hashes.iter())
        {
            // reset the utxos this consumed
            self.remove_spent_outpoints(transaction);

            // TODO: move this to the history tree UpdateWith.revert...()?
            // remove `transaction.hash` from `tx_loc_by_hash`
            assert!(
                self.tx_loc_by_hash.remove(transaction_hash).is_some(),
                "transactions must be present if block was added to chain"
            );

            // remove the shielded nullifiers

            // Sprout nullifiers
            let sprout_nfs: Vec<_> = transaction.sprout_nullifiers().collect();
            check::nullifier::remove_from_non_finalized_chain(
                &mut self.sprout_nullifiers,
                sprout_nfs,
            );

            // Sapling nullifiers
            let sapling_nfs: Vec<_> = transaction.sapling_nullifiers().collect();
            check::nullifier::remove_from_non_finalized_chain(
                &mut self.sapling_nullifiers,
                sapling_nfs,
            );

            // Orchard nullifiers
            let orchard_nfs: Vec<_> = transaction.orchard_nullifiers().collect();
            check::nullifier::remove_from_non_finalized_chain(
                &mut self.orchard_nullifiers,
                orchard_nfs,
            );

            // Ironwood nullifiers
            let ironwood_nfs: Vec<_> = transaction.ironwood_nullifiers().collect();
            check::nullifier::remove_from_non_finalized_chain(
                &mut self.ironwood_nullifiers,
                ironwood_nfs,
            );
        }

        // TODO: move these to the shielded UpdateWith.revert...()?
        self.remove_sprout_tree_and_anchor(position, height);
        self.remove_sapling_tree_and_anchor(position, height);
        self.remove_orchard_tree_and_anchor(position, height);
        self.remove_ironwood_tree_and_anchor(position, height);

        // TODO: move this to the history tree UpdateWith.revert...()?
        self.remove_history_tree(position, height);

        // revert the chain value pool balances, if needed
        // note that size is 0 because it isn't need for reverting
        self.revert_chain_with(&(*chain_value_pool_change, height, 0), position);
    }
}

// Transparent inputs
impl Chain {
    /// Indexes the outpoints that `transaction`, with hash `spending_tx_hash`, spends.
    fn add_spent_outpoints(
        &mut self,
        transaction: &Transaction,
        spending_tx_hash: &transaction::Hash,
    ) {
        #[cfg(not(feature = "indexer"))]
        let _ = spending_tx_hash;

        for spent_outpoint in transaction.spent_outpoints() {
            #[cfg(feature = "indexer")]
            let insert_value = *spending_tx_hash;
            #[cfg(not(feature = "indexer"))]
            let insert_value = ();

            // Index the spent outpoint in the chain
            let was_spend_newly_inserted = self
                .spent_utxos
                .insert(spent_outpoint, insert_value)
                .is_none();
            assert!(
                was_spend_newly_inserted,
                "unexpected duplicate spent output: should be checked earlier"
            );
        }
    }

    /// Removes the outpoints that `transaction` spends from the index.
    fn remove_spent_outpoints(&mut self, transaction: &Transaction) {
        for spent_outpoint in transaction.spent_outpoints() {
            // Revert the spent outpoint in the chain
            let was_spent_outpoint_removed = self.spent_utxos.remove(&spent_outpoint).is_some();
            assert!(
                was_spent_outpoint_removed,
                "spent_utxos must be present if block was added to chain"
            );
        }
    }
}

impl UpdateWith<(ValueBalance<NegativeAllowed>, Height, usize)> for Chain {
    #[allow(clippy::unwrap_in_result)]
    fn update_chain_tip_with(
        &mut self,
        (block_value_pool_change, height, size): &(ValueBalance<NegativeAllowed>, Height, usize),
    ) -> Result<(), ValidateContextError> {
        match self
            .chain_value_pools
            .add_chain_value_pool_change(*block_value_pool_change)
        {
            Ok(chain_value_pools) => {
                self.chain_value_pools = chain_value_pools;
                self.block_info_by_height
                    .insert(*height, BlockInfo::new(chain_value_pools, *size as u32));
            }
            Err(value_balance_error) => Err(ValidateContextError::AddValuePool {
                value_balance_error,
                chain_value_pools: Box::new(self.chain_value_pools),
                block_value_pool_change: Box::new(*block_value_pool_change),
                height: Some(*height),
            })?,
        };

        Ok(())
    }

    /// Revert the chain state using a block chain value pool change.
    ///
    /// When forking from the tip, subtract the block's chain value pool change.
    ///
    /// When finalizing the root, leave the chain value pool balances unchanged.
    /// [`ChainInner::chain_value_pools`] tracks the chain value pools for all finalized blocks, and
    /// the non-finalized blocks in this chain. So finalizing the root doesn't change the set of
    /// blocks it tracks.
    ///
    /// # Panics
    ///
    /// Panics if the chain pool value balance is invalid after we subtract the block value pool
    /// change.
    fn revert_chain_with(
        &mut self,
        (block_value_pool_change, height, _size): &(ValueBalance<NegativeAllowed>, Height, usize),
        position: RevertPosition,
    ) {
        use std::ops::Neg;

        if position == RevertPosition::Tip {
            self.chain_value_pools = self
                .chain_value_pools
                .add_chain_value_pool_change(block_value_pool_change.neg())
                .expect("reverting the tip will leave the pools in a previously valid state");
        }
        self.block_info_by_height.remove(height);
    }
}

/// Returns the serialized length of `block`'s Equihash solution, including its length prefix.
fn solution_size(block: &block::Block) -> u32 {
    let size = match block.header.solution {
        Solution::Common(_) => Solution::SERIALIZED_SIZE,
        Solution::Regtest(_) => Solution::REGTEST_SERIALIZED_SIZE,
    };

    u32::try_from(size).expect("solutions are shorter than a block, which fits in a u32")
}

impl Ord for Chain {
    /// Chain order for the [`NonFinalizedState`][1]'s `chain_set`.
    ///
    /// Chains with higher cumulative Proof of Work are [`Ordering::Greater`].
    /// Equal-work ties first prefer the tip most recently marked by `preciousblock`, treating
    /// it as received before other tips. This local preference is not persisted, is cleared when
    /// the chain is extended, and isn't copied to forks; it never overrides cumulative work.
    /// Remaining ties prefer the earlier [`received_time`][3] stamp set by the block verifier,
    /// implementing the consensus rule quoted below. Sibling blocks on Zcash always have equal work
    /// (`nBits` is fully determined by their ancestors), so without first-received
    /// preference, an already-adopted tip could be displaced by an equal-work
    /// sibling arriving arbitrarily later.
    ///
    /// The tip block hash remains as a final tie-breaker when receipt times
    /// are equal, so that the order is total. Chains whose tip has no receipt
    /// stamp (checkpoint sync, backup restore) compare as if received before
    /// any stamped block, like `zcashd`'s disk-loaded blocks, which all share
    /// `nSequenceId` 0.
    ///
    /// "At a given point in time, each full validator is aware of a set of candidate blocks.
    /// These form a tree rooted at the genesis block, where each node in the tree
    /// refers to its parent via the hashPrevBlock block header field.
    ///
    /// A path from the root toward the leaves of the tree consisting of a sequence
    /// of one or more valid blocks consistent with consensus rules,
    /// is called a valid block chain.
    ///
    /// In order to choose the best valid block chain in its view of the overall block tree,
    /// a node sums the work ... of all blocks in each valid block chain,
    /// and considers the valid block chain with greatest total work to be best.
    ///
    /// To break ties between leaf blocks, a node will prefer the block that it received first.
    ///
    /// The consensus protocol is designed to ensure that for any given block height,
    /// the vast majority of nodes should eventually agree on their best valid block chain
    /// up to that height."
    ///
    /// <https://zips.z.cash/protocol/protocol.pdf#blockchain>
    ///
    /// # Correctness
    ///
    /// `Chain::cmp` is used in a `BTreeSet`, so the fields accessed by `cmp` must not have
    /// interior mutability. The tip block's `received_time` is set by the block verifier
    /// before the block is pushed onto a chain, and is never modified afterwards.
    ///
    /// The precious preference must only change after removing a chain from
    /// [`NonFinalizedState::chain_set`][2], followed by reinsertion.
    ///
    /// `cmp` returns [`Ordering::Equal`] only when cumulative work, precious preference,
    /// receipt time, and tip hash match. Inserting an equal chain is a no-op;
    /// callers replacing an existing chain must remove it first.
    ///
    /// [1]: super::NonFinalizedState
    /// [2]: super::NonFinalizedState::chain_set
    /// [3]: ContextuallyVerifiedBlock::received_time
    fn cmp(&self, other: &Self) -> Ordering {
        self.partial_cumulative_work
            .cmp(&other.partial_cumulative_work)
            .then_with(|| self.is_precious.cmp(&other.is_precious))
            .then_with(|| {
                let self_tip = self
                    .tip_block()
                    .expect("non-finalized chains always have at least one block");
                let other_tip = other
                    .tip_block()
                    .expect("non-finalized chains always have at least one block");

                // Prefer the first-received tip: an EARLIER receipt time is a BETTER chain,
                // so it must compare `Greater` (the best chain is the greatest in the set).
                other_tip
                    .received_time
                    .cmp(&self_tip.received_time)
                    // This comparison is a tie-breaker within the local node, so it does not
                    // need to be consistent with the ordering on `ExpandedDifficulty` and
                    // `block::Hash`.
                    .then_with(|| self_tip.hash.0.cmp(&other_tip.hash.0))
            })
    }
}

impl PartialOrd for Chain {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Chain {
    /// Chain equality for [`NonFinalizedState::chain_set`][1], using proof of work,
    /// precious preference, the tip block's receipt time, then the tip block hash.
    ///
    /// [1]: super::NonFinalizedState::chain_set
    fn eq(&self, other: &Self) -> bool {
        self.partial_cmp(other) == Some(Ordering::Equal)
    }
}

impl Eq for Chain {}

#[cfg(test)]
impl Chain {
    /// Inserts the supplied Sapling note commitment subtree into the chain.
    pub(crate) fn insert_sapling_subtree(
        &mut self,
        subtree: NoteCommitmentSubtree<sapling_crypto::Node>,
    ) {
        self.inner
            .sapling_subtrees
            .insert(subtree.index, subtree.into_data());
    }

    /// Inserts the supplied Orchard note commitment subtree into the chain.
    pub(crate) fn insert_orchard_subtree(
        &mut self,
        subtree: NoteCommitmentSubtree<orchard::tree::Node>,
    ) {
        self.inner
            .orchard_subtrees
            .insert(subtree.index, subtree.into_data());
    }
}
