//! Checks that the finalized blocks follow the shielded pool freezes and the note creation
//! closures.
//!
//! Zebra doesn't verify the transactions of the blocks that it already stores when it starts. So
//! when a freeze height or a closure height is set, or lowered, Zebra checks the finalized
//! blocks at and above it before it syncs. It records the heights and the finalized tip of each
//! check in a file next to the database, so that later starts only check the blocks finalized
//! since then.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use zebra_chain::{
    block::{self, Height},
    diagnostic::task::WaitForPanics,
    parameters::{
        checkpoint::list::CheckpointList, NoteCreationClosureHeights, ShieldedPoolFreeze,
        ShieldedPoolFreezeHeights, ShieldedPoolFreezes,
    },
    shielded_pool::ShieldedPool,
};

use crate::{
    service::{check::anchors::OrchardAnchorClosure, ReadStateService},
    TransactionLocation, ZebraDb,
};

/// The name of the file that records the freeze heights and the finalized tip of the last check.
///
/// It is in the database directory, next to the database format version file.
pub(crate) const CHECKED_FREEZES_FILE_NAME: &str = "shielded_pool_freeze_heights";

/// The number of blocks between the progress logs of a check.
const PROGRESS_INTERVAL: u32 = 100_000;

/// A finalized block that has a component in a shielded pool that is frozen at its height.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error(
    "the finalized block {hash} at height {} has a component in the {pool} pool, which is frozen \
     from height {} by a {} freeze height. This node followed a chain that the freeze rejects. \
     Resynchronize it from below height {}: delete the state cache directory, or copy the blocks \
     below it to a new state with `zebrad copy-state --max-source-height {} --target-config-path \
     <new-config>`, where `<new-config>` sets a different `state.cache_dir`. If the network didn't \
     enforce the freeze, see the freeze announcement for a replacement height",
    height.0,
    freeze.height.0,
    freeze.source,
    height.0,
    height.0.saturating_sub(1)
)]
pub struct FrozenShieldedPoolBlockError {
    /// The hash of the block.
    pub hash: block::Hash,
    /// The height of the block.
    pub height: Height,
    /// The frozen pool that the block has a component in.
    pub pool: ShieldedPool,
    /// The pool's freeze.
    pub freeze: ShieldedPoolFreeze,
}

/// A finalized block that breaks the note creation closure of a pool at its height: it can
/// create a note in the pool, or it has Orchard pool actions with an anchor from the closure
/// height or later.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error(
    "the finalized block {hash} at height {} breaks the rules that close the {pool} pool to \
     note creation from height {}. This node followed a chain that the closure rejects. \
     Resynchronize it from below height {}: delete the state cache directory, or copy the \
     blocks below it to a new state with `zebrad copy-state --max-source-height {} \
     --target-config-path <new-config>`, where `<new-config>` sets a different \
     `state.cache_dir`. If the network didn't enforce the closure at that height, correct \
     `consensus.note_creation_closure_heights.{pool}`",
    height.0,
    closure_height.0,
    height.0,
    height.0.saturating_sub(1)
)]
pub struct NoteCreationClosedBlockError {
    /// The hash of the block.
    pub hash: block::Hash,
    /// The height of the block.
    pub height: Height,
    /// The pool whose closure the block breaks.
    pub pool: ShieldedPool,
    /// The first height at which the pool is closed to note creation.
    pub closure_height: Height,
}

/// A finalized block that a shielded pool freeze or a note creation closure rejects.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RejectedStoredBlockError {
    /// The block has a component in a frozen pool.
    #[error(transparent)]
    FrozenShieldedPool(#[from] FrozenShieldedPoolBlockError),

    /// The block breaks the note creation closure of a pool.
    #[error(transparent)]
    NoteCreationClosed(#[from] NoteCreationClosedBlockError),
}

/// The freeze heights and the note creation closure heights that Zebra checked the finalized
/// blocks under, and the finalized tip that it checked up to.
///
/// The record is a file of `key = value` lines, which is also valid TOML.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct CheckedFreezes {
    /// The finalized tip.
    tip: Option<(Height, block::Hash)>,

    /// The effective freeze height of each pool.
    freeze_heights: ShieldedPoolFreezeHeights,

    /// The effective note creation closure height of each pool.
    note_creation_closure_heights: NoteCreationClosureHeights,
}

impl CheckedFreezes {
    /// The comment at the start of the record.
    const HEADER: &'static str = "\
        # The shielded pool freeze heights and the note creation closure heights that Zebra\n\
        # checked its finalized blocks under, and the finalized tip it checked up to.\n\
        # Zebra rewrites this file on each start.\n";

    /// Returns the record of a check of the blocks up to `tip` under `freezes`.
    fn new(freezes: &ShieldedPoolFreezes, tip: Option<(Height, block::Hash)>) -> Self {
        let height = |pool| freezes.get(pool).map(|freeze| freeze.height);

        Self {
            tip,
            freeze_heights: ShieldedPoolFreezeHeights {
                sapling: height(ShieldedPool::Sapling),
                orchard: height(ShieldedPool::Orchard),
                ironwood: height(ShieldedPool::Ironwood),
            },
            note_creation_closure_heights: freezes.note_creation_closure_heights(),
        }
    }

    /// Returns the record as the contents of its file.
    fn to_file_contents(&self) -> String {
        let mut contents = Self::HEADER.to_string();
        if let Some((height, hash)) = self.tip {
            contents.push_str(&format!(
                "tip_height = {}\ntip_hash = \"{hash}\"\n",
                height.0
            ));
        }
        for pool in ShieldedPool::ALL {
            if let Some(height) = self.freeze_heights.get(pool) {
                contents.push_str(&format!("{pool} = {}\n", height.0));
            }
        }
        for (pool, height) in self.note_creation_closure_heights.iter() {
            contents.push_str(&format!("{pool}_note_creation_closure = {}\n", height.0));
        }

        contents
    }

    /// Returns the record in `contents`, or `None` if it isn't a valid record.
    fn from_file_contents(contents: &str) -> Option<Self> {
        let mut tip_height = None;
        let mut tip_hash = None;
        let mut freeze_heights = ShieldedPoolFreezeHeights::default();
        let mut note_creation_closure_heights = NoteCreationClosureHeights::default();

        for line in contents.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line.split_once('=')?;
            let value = value.trim();
            let height = || value.parse().ok().map(Height);
            // `false` for an unknown or repeated key.
            let is_new_key = match key.trim() {
                "tip_height" => tip_height.replace(height()?).is_none(),
                "tip_hash" => {
                    let hash: block::Hash =
                        value.strip_prefix('"')?.strip_suffix('"')?.parse().ok()?;
                    tip_hash.replace(hash).is_none()
                }
                "sapling" => freeze_heights.sapling.replace(height()?).is_none(),
                "orchard" => freeze_heights.orchard.replace(height()?).is_none(),
                "ironwood" => freeze_heights.ironwood.replace(height()?).is_none(),
                "sapling_note_creation_closure" => note_creation_closure_heights
                    .sapling
                    .replace(height()?)
                    .is_none(),
                "orchard_note_creation_closure" => note_creation_closure_heights
                    .orchard
                    .replace(height()?)
                    .is_none(),
                _ => false,
            };
            if !is_new_key {
                return None;
            }
        }

        let tip = match (tip_height, tip_hash) {
            (Some(height), Some(hash)) => Some((height, hash)),
            (None, None) => None,
            _ => return None,
        };

        Some(Self {
            tip,
            freeze_heights,
            note_creation_closure_heights,
        })
    }

    /// Reads the record at `path`, or returns `None` if it is missing or invalid.
    fn read(path: &Path) -> Option<Self> {
        let contents = std::fs::read_to_string(path).ok()?;
        let checked = Self::from_file_contents(&contents);

        if checked.is_none() {
            tracing::warn!(
                ?path,
                "ignoring an invalid shielded pool freeze check record: Zebra will check all the \
                 finalized blocks at and above the freeze heights"
            );
        }

        checked
    }

    /// Writes the record to `path`, replacing it atomically.
    fn write(&self, path: PathBuf) {
        match zebra_chain::common::atomic_write(path.clone(), self.to_file_contents().as_bytes()) {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => tracing::warn!(
                ?path,
                %error,
                "failed to replace the shielded pool freeze check record"
            ),
            Err(error) => tracing::warn!(
                ?path,
                %error,
                "failed to write the shielded pool freeze check record"
            ),
        }
    }

    /// Returns the tip that this previous check covered a rule up to, if it checked the rule
    /// from `checked_from` and is still valid for `db`, or `None` if it isn't. `rule_height` is
    /// the freeze height of a pool, or its note creation closure height.
    ///
    /// A previous check covers the blocks up to its tip if the tip is still in the finalized
    /// chain, and if it checked the rule from the same height or a lower one.
    fn checked_up_to(
        &self,
        db: &ZebraDb,
        checked_from: Option<Height>,
        rule_height: Height,
    ) -> Option<Height> {
        let (tip_height, tip_hash) = self.tip?;
        (checked_from? <= rule_height && db.hash(tip_height) == Some(tip_hash))
            .then_some(tip_height)
    }
}

impl ReadStateService {
    /// Checks that no finalized block at or above a freeze height in `shielded_pool_freezes` has
    /// a component in the frozen pool, that none at or above one of its note creation closure
    /// heights breaks that closure, and records the check next to the database.
    ///
    /// Blocks up to the highest checkpoint in `checkpoints` at or below the finalized tip aren't
    /// checked when the finalized block at that checkpoint has the checkpoint's hash, because
    /// they are in the checkpointed chain. Blocks up to the finalized tip of a previous check that
    /// is still in the finalized chain aren't checked again, for the rules that check covered from
    /// the same height or a lower one.
    ///
    /// The non-finalized blocks don't need a check: Zebra doesn't restore a non-finalized block
    /// that breaks these rules from its backup.
    ///
    /// # Errors
    ///
    /// Returns the lowest finalized block that breaks a rule. Doesn't record the check then.
    pub async fn check_stored_chain_shielded_pool_freezes(
        &self,
        shielded_pool_freezes: ShieldedPoolFreezes,
        checkpoints: Arc<CheckpointList>,
    ) -> Result<(), RejectedStoredBlockError> {
        let db = self.db.clone();

        tokio::task::spawn_blocking(move || {
            check_finalized_blocks(&db, &shielded_pool_freezes, &checkpoints)
        })
        .wait_for_panics()
        .await
    }
}

/// Checks the finalized blocks in `db`, and records the check.
///
/// See [`ReadStateService::check_stored_chain_shielded_pool_freezes`].
fn check_finalized_blocks(
    db: &ZebraDb,
    freezes: &ShieldedPoolFreezes,
    checkpoints: &CheckpointList,
) -> Result<(), RejectedStoredBlockError> {
    let path = db.path().join(CHECKED_FREEZES_FILE_NAME);
    let tip = db.tip();
    let previous = CheckedFreezes::read(&path);

    // The blocks up to a checkpoint that the finalized chain has are in the checkpointed chain,
    // which follows the freezes and the closures: a configured height is above the last checkpoint,
    // and a release builds in a height that the network enforced. Zebra checks the finalized
    // blocks at the checkpoint heights against the checkpoint list after it starts, so a finalized
    // chain that doesn't have the checkpoint is checked from the freeze and closure heights here.
    let after_checkpoints = tip
        .and_then(|(tip_height, _)| checkpoints.max_height_in_range(..=tip_height))
        .filter(|&height| db.hash(height) == checkpoints.hash(height))
        .and_then(|height| height.next().ok())
        .unwrap_or(Height::MIN);

    // Returns the height that the check of a rule starts at, or `None` if its blocks are all
    // checked. The rule applies from `rule_height`, and the previous check covered it from
    // `checked_from`.
    let start = |rule_height: Height, checked_from: &dyn Fn(&CheckedFreezes) -> Option<Height>| {
        let (tip_height, _) = tip?;
        let after_previous_check = previous
            .as_ref()
            .and_then(|previous| previous.checked_up_to(db, checked_from(previous), rule_height))
            .and_then(|checked_tip| checked_tip.next().ok())
            .unwrap_or(Height::MIN);

        let start = rule_height.max(after_checkpoints).max(after_previous_check);
        (start <= tip_height).then_some(start)
    };

    // The height that the check of each pool starts at.
    let starts: Vec<(ShieldedPool, ShieldedPoolFreeze, Height)> = freezes
        .iter()
        .filter_map(|(pool, freeze)| {
            let start = start(freeze.height, &|previous| previous.freeze_heights.get(pool))?;
            Some((pool, freeze, start))
        })
        .collect();
    // The lowest height that the check of a note creation closure starts at. From there, the
    // check covers the closure of every pool: the scan reads those blocks anyway.
    let closure_start = freezes
        .note_creation_closure_heights()
        .iter()
        .filter_map(|(pool, height)| {
            start(height, &|previous| {
                previous.note_creation_closure_heights.get(pool)
            })
        })
        .min();
    let orchard_anchor_closure = OrchardAnchorClosure::new(freezes);

    if let (Some((tip_height, _)), Some(first)) = (
        tip,
        starts
            .iter()
            .map(|(_, _, start)| *start)
            .chain(closure_start)
            .min(),
    ) {
        tracing::info!(
            from = ?first,
            to = ?tip_height,
            "checking the finalized blocks against the shielded pool freeze heights and the note \
             creation closure heights"
        );
        let started = Instant::now();
        let mut last_progress = first;

        // The finalized state has the transactions of every finalized block, so a block that
        // breaks no rule is one that the check has read.
        //
        // TODO: when the state can prune block bodies, refuse to start when a check would start
        // below the lowest stored body, instead of recording blocks that the check couldn't read.
        let transactions = db.transactions_by_location_range(
            TransactionLocation::min_for_height(first)
                ..=TransactionLocation::max_for_height(tip_height),
        );
        for (location, transaction) in transactions {
            let height = location.height;
            if height.0 >= last_progress.0.saturating_add(PROGRESS_INTERVAL) {
                tracing::info!(?height, to = ?tip_height, "checking the finalized blocks against the shielded pool freeze heights and the note creation closure heights");
                last_progress = height;
            }

            let frozen = starts
                .iter()
                .find(|(pool, _, start)| height >= *start && transaction.uses_shielded_pool(*pool));
            if let Some(&(pool, freeze, _)) = frozen {
                return Err(FrozenShieldedPoolBlockError {
                    hash: db
                        .hash(height)
                        .expect("the block of a finalized transaction is finalized"),
                    height,
                    pool,
                    freeze,
                }
                .into());
            }

            // A finalized block's Orchard anchor is the final treestate of an earlier block,
            // so the rule on anchors only has to find the anchors from the closure height.
            let closed = closure_start
                .filter(|start| height >= *start)
                .and_then(|_| {
                    freezes
                        .note_creation_closure_broken_by(&transaction, height)
                        .or_else(|| {
                            let closure = orchard_anchor_closure.as_ref()?;
                            let anchor = transaction.orchard_anchor()?;
                            closure
                                .rejects(db, None, &anchor, height)
                                .then(|| (ShieldedPool::Orchard, closure.height()))
                        })
                });
            if let Some((pool, closure_height)) = closed {
                return Err(NoteCreationClosedBlockError {
                    hash: db
                        .hash(height)
                        .expect("the block of a finalized transaction is finalized"),
                    height,
                    pool,
                    closure_height,
                }
                .into());
            }
        }

        tracing::info!(
            elapsed = ?started.elapsed(),
            "the finalized blocks follow the shielded pool freeze heights and the note creation \
             closure heights"
        );
    }

    CheckedFreezes::new(freezes, tip).write(path);

    Ok(())
}

#[cfg(test)]
mod tests;
