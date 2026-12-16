//! The rule on Orchard anchors of the note creation closure.

use std::{collections::HashSet, sync::Arc};

use tokio::sync::watch;

use zebra_chain::{block::Height, orchard, parameters::ShieldedPoolFreezes};

use crate::service::{finalized_state::ZebraDb, non_finalized_state::Chain};

/// The Orchard roots that the finalized blocks from a closure height changed the Orchard note
/// commitment tree to.
#[derive(Clone, Debug, Default)]
struct FinalizedRoots {
    /// The finalized height that `roots` is complete up to, or `None` before the first lookup.
    up_to: Option<Height>,

    /// The roots.
    roots: HashSet<orchard::tree::Root>,
}

/// The rule on Orchard anchors of the draft ZIP "Closing the Sapling and Orchard Pools to Note
/// Creation" (<https://github.com/zcash/zips/pull/1582>), for the note creation closure height of
/// the Orchard pool.
///
/// # Consensus
///
/// From the note creation closure height onward:
///
/// > If a transaction contains any Orchard-pool Action descriptions, the anchor that applies to
/// > them MUST refer to the final Orchard-pool treestate of a block of height less than
/// > NoteCreationClosureHeight.
///
/// <https://github.com/zcash/zips/pull/1582>
///
/// The Orchard note commitment tree keeps growing from the closure height, because Orchard pool
/// actions still append a note commitment each. The state finds an anchor by its root, without
/// the height of its block, so this rule finds the anchors that it rejects instead: the roots
/// that the blocks from the closure height changed the tree to.
///
/// It keeps those roots of the finalized blocks in memory: one root of 32 bytes for each block
/// from the closure height that has Orchard pool actions. The first lookup after a start reads
/// them from the finalized state, and later lookups read the ones finalized since. The set stops
/// growing if a network upgrade stops appending to the Orchard tree, as the draft ZIP allows.
#[derive(Clone, Debug)]
pub(crate) struct OrchardAnchorClosure {
    /// The first height at which the Orchard pool is closed to note creation.
    height: Height,

    /// The roots of the finalized blocks from `height`, which a lookup reads from the finalized
    /// state once. Clones share this channel, so they share the roots that any of them has read.
    finalized_roots: watch::Sender<Arc<FinalizedRoots>>,
}

impl OrchardAnchorClosure {
    /// Returns the rule for the note creation closure height of the Orchard pool in
    /// `shielded_pool_freezes`, or `None` if the pool has no closure height.
    pub(crate) fn new(shielded_pool_freezes: &ShieldedPoolFreezes) -> Option<Self> {
        let height = shielded_pool_freezes
            .note_creation_closure_heights()
            .orchard?;

        Some(Self {
            height,
            finalized_roots: watch::Sender::new(Arc::default()),
        })
    }

    /// Returns the first height at which the Orchard pool is closed to note creation.
    pub(crate) fn height(&self) -> Height {
        self.height
    }

    /// Returns `true` if a transaction at `height` breaks the rule with the Orchard `anchor`.
    ///
    /// The caller checks first that `anchor` is the final Orchard treestate of a block in `chain`
    /// or `db`. `chain` is the non-finalized chain below the transaction's block, if it has
    /// non-finalized blocks below it.
    pub(crate) fn rejects(
        &self,
        db: &ZebraDb,
        chain: Option<&Arc<Chain>>,
        anchor: &orchard::tree::Root,
        height: Height,
    ) -> bool {
        if height < self.height {
            return false;
        }

        // The tree only grows, so the root of a block from the closure height is also the root
        // of a block below it only if the tree hasn't changed since the last block below it.
        let root_at = |height: Height| {
            chain
                .and_then(|chain| chain.orchard_anchors_by_height.get(&height).copied())
                .or_else(|| db.orchard_tree_by_height(&height).map(|tree| tree.root()))
        };
        if self.height.previous().ok().and_then(root_at) == Some(*anchor) {
            return false;
        }

        chain.is_some_and(|chain| {
            chain
                .orchard_anchors_by_height
                .range(self.height..)
                .any(|(_, root)| root == anchor)
        }) || self.finalized_roots_contain(db, anchor)
    }

    /// Returns `true` if a finalized block in `db` from the closure height changed the Orchard
    /// note commitment tree to `root`.
    ///
    /// Reads the tree changes that were finalized since the last lookup, and adds their roots to
    /// the shared roots. A finalized block is never rolled back, so the roots that were read stay
    /// valid.
    fn finalized_roots_contain(&self, db: &ZebraDb, root: &orchard::tree::Root) -> bool {
        let Some(tip) = db.finalized_tip_height().filter(|tip| *tip >= self.height) else {
            return false;
        };

        let known = self.finalized_roots.borrow().clone();
        if known.up_to >= Some(tip) {
            return known.roots.contains(root);
        }

        // The finalized state stores a tree only at the heights where it changed.
        let from = known
            .up_to
            .and_then(|up_to| up_to.next().ok())
            .unwrap_or(self.height);
        let new_roots: Vec<orchard::tree::Root> = db
            .orchard_tree_by_height_range(from..=tip)
            .map(|(_, tree)| tree.root())
            .collect();
        let contains = known.roots.contains(root) || new_roots.contains(root);

        // Give up this lookup's handle on the shared roots, so that they are extended in place
        // unless another lookup is reading them.
        drop(known);

        // Another clone can have read further in the meantime. The shared roots never go back,
        // so they have every root below `from`, and adding a root again changes nothing.
        self.finalized_roots.send_if_modified(|current| {
            let is_further = current.up_to < Some(tip);
            if is_further {
                let current = Arc::make_mut(current);
                current.roots.extend(new_roots);
                current.up_to = Some(tip);
            }
            is_further
        });

        contains
    }
}
