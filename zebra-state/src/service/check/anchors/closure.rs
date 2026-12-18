//! The rule on Orchard anchors of the note creation closure.

use std::{collections::HashSet, sync::Arc};

use tokio::sync::watch;

use zebra_chain::{block::Height, orchard, parameters::ShieldedPoolFreezes};

use crate::service::{finalized_state::ZebraDb, non_finalized_state::Chain};

/// The Orchard roots that the finalized blocks from a closure height changed the Orchard note
/// commitment tree to.
#[derive(Debug, Default)]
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
/// from the closure height that has Orchard pool actions. A node reads them from the finalized
/// state when it starts and after its checkpoint sync, and each lookup reads the ones finalized
/// since. The set stops growing if a network upgrade stops appending to the Orchard tree, as the
/// draft ZIP allows.
#[derive(Clone, Debug)]
pub(crate) struct OrchardAnchorClosure {
    /// The first height at which the Orchard pool is closed to note creation.
    height: Height,

    /// The roots of the finalized blocks from `height`, which a lookup reads from the finalized
    /// state once. Clones share this channel, so they share the roots that any of them has read.
    finalized_roots: watch::Sender<FinalizedRoots>,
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
            finalized_roots: watch::Sender::new(FinalizedRoots::default()),
        })
    }

    /// Returns the first height at which the Orchard pool is closed to note creation.
    pub(crate) fn height(&self) -> Height {
        self.height
    }

    /// Returns `true` if a transaction in a block at `height` breaks the rule with the Orchard
    /// `anchor`. A transaction below the closure height never does.
    ///
    /// The caller checks first that `anchor` is the final Orchard treestate of a block in `chain`
    /// or `db`. `chain` is the non-finalized chain below the transaction's block, if it has
    /// non-finalized blocks below it.
    pub(crate) fn rejects(
        &self,
        db: &ZebraDb,
        chain: Option<&Arc<Chain>>,
        height: Height,
        anchor: &orchard::tree::Root,
    ) -> bool {
        if height < self.height {
            return false;
        }

        let is_root_from_closure = chain.is_some_and(|chain| {
            // The chain's set of anchors has the root of each of its blocks, so a root that
            // isn't in the set isn't the root of one of its blocks from the closure height.
            chain.orchard_anchors.contains(anchor)
                && chain
                    .orchard_anchors_by_height
                    .range(self.height..)
                    .any(|(_, root)| root == anchor)
        }) || self.finalized_roots_contain(db, anchor);
        if !is_root_from_closure {
            return false;
        }

        // The tree only grows, so the root of a block from the closure height is also the root
        // of a block below it only if the tree hasn't changed since the last block below it.
        let root_at = |height: Height| {
            chain
                .and_then(|chain| chain.orchard_anchors_by_height.get(&height).copied())
                .or_else(|| db.orchard_tree_by_height(&height).map(|tree| tree.root()))
        };
        self.height.previous().ok().and_then(root_at) != Some(*anchor)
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

        let (up_to, is_known_root) = {
            let known = self.finalized_roots.borrow();
            (known.up_to, known.roots.contains(root))
        };
        if up_to >= Some(tip) {
            return is_known_root;
        }

        is_known_root || self.read_finalized_roots(db, up_to, tip).contains(root)
    }

    /// Reads the roots of the finalized blocks in `db` from the closure height into the shared
    /// roots. A node does this when it starts, and when it has committed its checkpoint-verified
    /// blocks, whose anchors it doesn't check. So the first lookup, in a block commit or a
    /// mempool request, doesn't read them all.
    pub(crate) fn load_finalized_roots(&self, db: &ZebraDb) {
        let Some(tip) = db.finalized_tip_height().filter(|tip| *tip >= self.height) else {
            return;
        };

        let up_to = self.finalized_roots.borrow().up_to;
        if up_to < Some(tip) {
            self.read_finalized_roots(db, up_to, tip);
        }
    }

    /// Reads the roots that the finalized blocks in `db` above `up_to`, or from the closure
    /// height, up to `tip` changed the Orchard tree to. Adds them to the shared roots, and
    /// returns them.
    fn read_finalized_roots(
        &self,
        db: &ZebraDb,
        up_to: Option<Height>,
        tip: Height,
    ) -> Vec<orchard::tree::Root> {
        // The finalized state stores a tree only at the heights where it changed.
        let from = up_to
            .and_then(|up_to| up_to.next().ok())
            .unwrap_or(self.height);
        let new_roots: Vec<orchard::tree::Root> = db
            .orchard_tree_by_height_range(from..=tip)
            .map(|(_, tree)| tree.root())
            .collect();

        // Another clone can have read further in the meantime. The shared roots never go back,
        // so they have every root below `from`, and adding a root again changes nothing.
        self.finalized_roots.send_if_modified(|known| {
            let is_further = known.up_to < Some(tip);
            if is_further {
                known.roots.extend(new_roots.iter().copied());
                known.up_to = Some(tip);
            }
            is_further
        });

        new_roots
    }

    /// Returns the finalized height that the shared roots are complete up to.
    #[cfg(test)]
    pub(crate) fn finalized_roots_read_up_to(&self) -> Option<Height> {
        self.finalized_roots.borrow().up_to
    }
}
