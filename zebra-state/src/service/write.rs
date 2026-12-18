//! Writing blocks to the finalized and non-finalized states.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use indexmap::IndexMap;
use tokio::sync::{
    mpsc::{UnboundedReceiver, UnboundedSender},
    oneshot, watch,
};

use tracing::Span;
use zebra_chain::{
    block::{self, Height},
    parallel::tree::NoteCommitmentTrees,
};

use crate::{
    constants::MAX_BLOCK_REORG_HEIGHT,
    service::{
        check,
        finalized_state::{FinalizedState, ZebraDb},
        non_finalized_state::NonFinalizedState,
        precomputed_trees::PrecomputedTrees,
        queued_blocks::{QueuedCheckpointVerified, QueuedSemanticallyVerified},
        read, ChainTipBlock, ChainTipSender, InvalidateError, PreciousError, ReconsiderError,
    },
    GetBlockTemplateChainInfo, SemanticallyVerifiedBlock, ValidateContextError,
};

// These types are used in doc links
#[allow(unused_imports)]
use crate::service::{
    chain_tip::{ChainTipChange, LatestChainTip},
    non_finalized_state::Chain,
};

/// The maximum size of the parent error map.
///
/// We allow enough space for multiple concurrent chain forks with errors.
const PARENT_ERROR_MAP_LIMIT: usize = MAX_BLOCK_REORG_HEIGHT as usize * 2;

/// Run contextual validation on the prepared block and add it to the
/// non-finalized state if it is contextually valid.
#[tracing::instrument(
    level = "debug",
    skip(finalized_state, non_finalized_state, prepared),
    fields(
        height = ?prepared.height,
        hash = %prepared.hash,
        chains = non_finalized_state.chain_count()
    )
)]
pub(crate) fn validate_and_commit_non_finalized(
    finalized_state: &ZebraDb,
    non_finalized_state: &mut NonFinalizedState,
    prepared: SemanticallyVerifiedBlock,
) -> Result<(), ValidateContextError> {
    check::initial_contextual_validity(finalized_state, non_finalized_state, &prepared)?;
    let parent_hash = prepared.block.header.previous_block_hash;

    if finalized_state.finalized_tip_hash() == parent_hash {
        non_finalized_state.commit_new_chain(prepared, finalized_state)?;
    } else {
        non_finalized_state.commit_block(prepared, finalized_state)?;
    }

    Ok(())
}

/// Finalizes the best chain's root blocks while [`NonFinalizedState::should_finalize_root`].
fn finalize_root_blocks(
    finalized_state: &mut FinalizedState,
    non_finalized_state: &mut NonFinalizedState,
    prev_finalized_note_commitment_trees: &mut Option<NoteCommitmentTrees>,
) {
    while non_finalized_state.should_finalize_root() {
        tracing::trace!("finalizing a block past the reorg or index entry limit");
        let contextually_verified_with_trees = non_finalized_state.finalize();
        *prev_finalized_note_commitment_trees = finalized_state
            .commit_finalized_direct(
                contextually_verified_with_trees,
                prev_finalized_note_commitment_trees.take(),
                "commit contextually-verified request",
            )
            .expect(
                "unexpected finalized block commit error: note commitment and history trees were \
                 already checked by the non-finalized state",
            )
            .1
            .into();
    }
}

/// What the block write task did with a non-finalized block, so the state service can update the
/// blocks and outputs it tracks as sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NonFinalizedWriteOutcome {
    /// The block was rejected, or evicted from every chain, so it isn't in the state.
    Rejected(block::Hash),

    /// The block was committed, and the state published to readers contains it.
    Committed(block::Hash),

    /// The block was invalidated and is back in a chain, at this height, so the state has it
    /// again.
    Reconsidered(block::Hash, block::Height),
}

/// Sends the hashes of blocks evicted from the non-finalized state on `non_finalized_rejected_sender`,
/// so the state service accepts them again if the network extends their chain.
///
/// Returns `true` if any blocks were evicted.
fn forget_evicted_blocks(
    non_finalized_state: &mut NonFinalizedState,
    non_finalized_rejected_sender: &UnboundedSender<NonFinalizedWriteOutcome>,
) -> bool {
    let evicted = non_finalized_state.take_evicted_block_hashes();
    for &hash in &evicted {
        // If the receiver was dropped, the state service is shutting down.
        let _ = non_finalized_rejected_sender.send(NonFinalizedWriteOutcome::Rejected(hash));
    }

    !evicted.is_empty()
}

/// Finalizes root blocks after a commit, then reports and publishes any forks that finalizing
/// evicted, because [`NonFinalizedState::finalize`] re-inserts the remaining chains under the
/// fork limits.
fn finalize_root_blocks_and_forget_evicted(
    finalized_state: &mut FinalizedState,
    non_finalized_state: &mut NonFinalizedState,
    prev_finalized_note_commitment_trees: &mut Option<NoteCommitmentTrees>,
    non_finalized_rejected_sender: &UnboundedSender<NonFinalizedWriteOutcome>,
    chain_tip_sender: &mut ChainTipSender,
    non_finalized_state_sender: &watch::Sender<NonFinalizedState>,
    backup_dir_path: Option<&Path>,
) {
    finalize_root_blocks(
        finalized_state,
        non_finalized_state,
        prev_finalized_note_commitment_trees,
    );

    if forget_evicted_blocks(non_finalized_state, non_finalized_rejected_sender) {
        update_latest_chain_channels(
            non_finalized_state,
            &finalized_state.db,
            chain_tip_sender,
            non_finalized_state_sender,
            backup_dir_path,
        );
    }
}

/// Update the [`LatestChainTip`], [`ChainTipChange`], and `non_finalized_state_sender`
/// channels with the latest state. If there is no non-finalized chain, use the
/// finalized tip.
///
/// If `backup_dir_path` is `Some`, the non-finalized state is written to the backup
/// directory before updating the channels.
///
/// Returns the latest chain tip height, or `None` if both states are empty.
#[instrument(
    level = "debug",
    skip(
        non_finalized_state,
        finalized_state,
        chain_tip_sender,
        non_finalized_state_sender,
        backup_dir_path,
    ),
    fields(chains = non_finalized_state.chain_count())
)]
fn update_latest_chain_channels(
    non_finalized_state: &NonFinalizedState,
    finalized_state: &ZebraDb,
    chain_tip_sender: &mut ChainTipSender,
    non_finalized_state_sender: &watch::Sender<NonFinalizedState>,
    backup_dir_path: Option<&Path>,
) -> Option<block::Height> {
    // The tip only needs the block's transactions and hashes, so don't copy its UTXO maps.
    let non_finalized_tip = non_finalized_state
        .best_tip_block()
        .map(ChainTipBlock::from);
    let tip_block_height = if let Some(tip) = &non_finalized_tip {
        Some(tip.height)
    } else {
        finalized_state.finalized_tip_height()
    };

    if let Some(backup_dir_path) = backup_dir_path {
        non_finalized_state.write_to_backup(backup_dir_path);
    }

    // If the final receiver was just dropped, ignore the error.
    let _ = non_finalized_state_sender.send(non_finalized_state.clone());

    if let Some(tip) = non_finalized_tip {
        chain_tip_sender.set_best_non_finalized_tip(tip);
    } else {
        let finalized_tip = finalized_state
            .tip_block()
            .expect("the finalized tip must have a complete stored body")
            .map(crate::CheckpointVerifiedBlock::from)
            .map(ChainTipBlock::from);
        chain_tip_sender.clear_best_non_finalized_tip(finalized_tip);
    }

    tip_block_height
}

/// A worker task that reads, validates, and writes blocks to the
/// `finalized_state` or `non_finalized_state`.
struct WriteBlockWorkerTask {
    finalized_block_write_receiver: UnboundedReceiver<QueuedCheckpointVerified>,
    non_finalized_block_write_receiver: UnboundedReceiver<NonFinalizedWriteMessage>,
    finalized_state: FinalizedState,
    non_finalized_state: NonFinalizedState,
    /// Signals the [`crate::service::StateService`] that a finalized block commit failed,
    /// carrying the durable finalized tip height and hash to reset to.
    invalid_block_reset_sender: UnboundedSender<(Option<block::Height>, block::Hash)>,
    /// Signals the [`crate::service::StateService`] that a non-finalized block was rejected by
    /// the write task, so its hash should be removed from
    /// `non_finalized_block_write_sent_hashes`.
    ///
    /// Without this, a rejected same-hash block locks out a later honest
    /// re-delivery of a block at the same hash as a "duplicate" until restart
    /// or reorg.
    non_finalized_rejected_sender: UnboundedSender<NonFinalizedWriteOutcome>,
    chain_tip_sender: ChainTipSender,
    non_finalized_state_sender: watch::Sender<NonFinalizedState>,
    /// If `Some`, the non-finalized state is written to this backup directory
    /// synchronously before each channel update, instead of via the async backup task.
    backup_dir_path: Option<PathBuf>,
}

/// The message type for the non-finalized block write task channel.
pub enum NonFinalizedWriteMessage {
    /// A newly downloaded and semantically verified block prepared for
    /// contextual validation and insertion into the non-finalized state.
    Commit(QueuedSemanticallyVerified),
    /// The hash of a block that should be invalidated and removed from
    /// the non-finalized state, if present.
    Invalidate {
        hash: block::Hash,
        rsp_tx: oneshot::Sender<Result<block::Hash, InvalidateError>>,
    },
    /// The hash of a block that was previously invalidated but should be
    /// reconsidered and reinserted into the non-finalized state.
    Reconsider {
        hash: block::Hash,
        rsp_tx: oneshot::Sender<Result<Vec<block::Hash>, ReconsiderError>>,
    },
    /// A block whose proof of work is valid, but which is still being verified.
    ///
    /// The block write task computes the chain info for mining on top of it, and keeps the
    /// block's note commitment trees for its commit. Computing them here, in order with the
    /// commits, means the work is always based on the latest committed tip, and the commit of
    /// the same block never computes its trees at the same time.
    MiningCandidate {
        block: Arc<block::Block>,
        rsp_tx: oneshot::Sender<Option<GetBlockTemplateChainInfo>>,
    },
    // Portions copyright (c) 2026 Zakura Contributors, licensed under the MIT license or the
    // Apache License, Version 2.0, at your option.
    // Adapted from zakura-core/zakura#1117 (https://github.com/zakura-core/zakura/pull/1117).
    /// The hash of a block to prefer over equal-work chain tips.
    Precious {
        hash: block::Hash,
        rsp_tx: oneshot::Sender<Result<block::Hash, PreciousError>>,
    },
}

impl From<QueuedSemanticallyVerified> for NonFinalizedWriteMessage {
    fn from(block: QueuedSemanticallyVerified) -> Self {
        NonFinalizedWriteMessage::Commit(block)
    }
}

/// A worker with a task that reads, validates, and writes blocks to the
/// `finalized_state` or `non_finalized_state` and channels for sending
/// it blocks.
#[derive(Clone, Debug)]
pub(super) struct BlockWriteSender {
    /// A channel to send blocks to the `block_write_task`,
    /// so they can be written to the [`NonFinalizedState`].
    pub non_finalized: Option<tokio::sync::mpsc::UnboundedSender<NonFinalizedWriteMessage>>,

    /// A channel to send blocks to the `block_write_task`,
    /// so they can be written to the [`FinalizedState`].
    ///
    /// This sender is dropped after the state has finished sending all the checkpointed blocks,
    /// and the lowest semantically verified block arrives.
    pub finalized: Option<tokio::sync::mpsc::UnboundedSender<QueuedCheckpointVerified>>,
}

impl BlockWriteSender {
    /// Creates a new [`BlockWriteSender`] with the given receivers and states.
    #[instrument(
        level = "debug",
        skip_all,
        fields(
            network = %non_finalized_state.network
        )
    )]
    pub fn spawn(
        finalized_state: FinalizedState,
        non_finalized_state: NonFinalizedState,
        chain_tip_sender: ChainTipSender,
        non_finalized_state_sender: watch::Sender<NonFinalizedState>,
        should_use_finalized_block_write_sender: bool,
        backup_dir_path: Option<PathBuf>,
    ) -> (
        Self,
        tokio::sync::mpsc::UnboundedReceiver<(Option<block::Height>, block::Hash)>,
        tokio::sync::mpsc::UnboundedReceiver<NonFinalizedWriteOutcome>,
        Option<Arc<std::thread::JoinHandle<()>>>,
    ) {
        // Security: The number of blocks in these channels is limited by
        //           the syncer and inbound lookahead limits.
        let (non_finalized_block_write_sender, non_finalized_block_write_receiver) =
            tokio::sync::mpsc::unbounded_channel();
        let (finalized_block_write_sender, finalized_block_write_receiver) =
            tokio::sync::mpsc::unbounded_channel();
        let (invalid_block_reset_sender, invalid_block_write_reset_receiver) =
            tokio::sync::mpsc::unbounded_channel();
        let (non_finalized_rejected_sender, non_finalized_rejected_receiver) =
            tokio::sync::mpsc::unbounded_channel();

        let span = Span::current();
        let task = std::thread::spawn(move || {
            span.in_scope(|| {
                WriteBlockWorkerTask {
                    finalized_block_write_receiver,
                    non_finalized_block_write_receiver,
                    finalized_state,
                    non_finalized_state,
                    invalid_block_reset_sender,
                    non_finalized_rejected_sender,
                    chain_tip_sender,
                    non_finalized_state_sender,
                    backup_dir_path,
                }
                .run()
            })
        });

        (
            Self {
                non_finalized: Some(non_finalized_block_write_sender),
                finalized: should_use_finalized_block_write_sender
                    .then_some(finalized_block_write_sender),
            },
            invalid_block_write_reset_receiver,
            non_finalized_rejected_receiver,
            Some(Arc::new(task)),
        )
    }
}

impl WriteBlockWorkerTask {
    /// Reads blocks from the channels, writes them to the `finalized_state` or `non_finalized_state`,
    /// sends any errors on the `invalid_block_reset_sender`, then updates the `chain_tip_sender` and
    /// `non_finalized_state_sender`.
    #[instrument(
        level = "debug",
        skip(self),
        fields(
            network = %self.non_finalized_state.network
        )
    )]
    pub fn run(mut self) {
        let Self {
            finalized_block_write_receiver,
            non_finalized_block_write_receiver,
            finalized_state,
            non_finalized_state,
            invalid_block_reset_sender,
            non_finalized_rejected_sender,
            chain_tip_sender,
            non_finalized_state_sender,
            backup_dir_path,
        } = &mut self;

        let mut prev_finalized_note_commitment_trees = None;

        // Write all the finalized blocks sent by the state,
        // until the state closes the finalized block channel's sender.
        while let Some(ordered_block) = finalized_block_write_receiver.blocking_recv() {
            // TODO: split these checks into separate functions

            if invalid_block_reset_sender.is_closed() {
                info!("StateService closed the block reset channel. Is Zebra shutting down?");
                return;
            }

            // Discard any children of invalid blocks in the channel
            //
            // `commit_finalized()` requires blocks in height order.
            // So if there has been a block commit error,
            // we need to drop all the descendants of that block,
            // until we receive a block at the required next height.
            let next_valid_height = finalized_state
                .db
                .finalized_tip_height()
                .map(|height| (height + 1).expect("committed heights are valid"))
                .unwrap_or(Height(0));

            if ordered_block.0.height != next_valid_height {
                debug!(
                    ?next_valid_height,
                    invalid_height = ?ordered_block.0.height,
                    invalid_hash = ?ordered_block.0.hash,
                    "got a block that was the wrong height. \
                     Assuming a parent block failed, and dropping this block",
                );

                // We don't want to send a reset here, because it could overwrite a valid sent hash
                std::mem::drop(ordered_block);
                continue;
            }

            // Try committing the block
            match finalized_state
                .commit_finalized(ordered_block, prev_finalized_note_commitment_trees.take())
            {
                Ok((tip_block, note_commitment_trees)) => {
                    prev_finalized_note_commitment_trees = Some(note_commitment_trees);
                    chain_tip_sender.set_finalized_tip(tip_block);
                }
                Err(error) => {
                    let finalized_tip = finalized_state.db.tip();

                    // The last block in the queue failed, so we can't commit the next block.
                    // Instead, we need to reset the state queue,
                    // and discard any children of the invalid block in the channel.
                    info!(
                        ?error,
                        last_valid_height = ?finalized_tip.map(|tip| tip.0),
                        last_valid_hash = ?finalized_tip.map(|tip| tip.1),
                        "committing a block to the finalized state failed, resetting state queue",
                    );

                    let send_result = invalid_block_reset_sender.send((
                        finalized_state.db.finalized_tip_height(),
                        finalized_state.db.finalized_tip_hash(),
                    ));

                    if send_result.is_err() {
                        info!(
                            "StateService closed the block reset channel. Is Zebra shutting down?"
                        );
                        return;
                    }
                }
            }
        }

        // Do this check even if the channel got closed before any finalized blocks were sent.
        // This can happen if we're past the finalized tip.
        if invalid_block_reset_sender.is_closed() {
            info!("StateService closed the block reset channel. Is Zebra shutting down?");
            return;
        }

        // A restored backup can hold more blocks than the limits allow, so finalize them before
        // committing any new blocks.
        let restored_root = non_finalized_state.root_height();
        finalize_root_blocks(
            finalized_state,
            non_finalized_state,
            &mut prev_finalized_note_commitment_trees,
        );
        if non_finalized_state.root_height() != restored_root {
            forget_evicted_blocks(non_finalized_state, non_finalized_rejected_sender);
            update_latest_chain_channels(
                non_finalized_state,
                &finalized_state.db,
                chain_tip_sender,
                non_finalized_state_sender,
                backup_dir_path.as_deref(),
            );
        }

        // Save any errors to propagate down to queued child blocks
        let mut parent_error_map: IndexMap<block::Hash, ValidateContextError> = IndexMap::new();

        // The note commitment trees of the latest mining candidate, for its commit to reuse.
        let mut candidate_trees: Option<PrecomputedTrees> = None;

        while let Some(msg) = non_finalized_block_write_receiver.blocking_recv() {
            let (queued_child, rsp_tx, contextual) = match msg {
                NonFinalizedWriteMessage::Commit(queued_child) => queued_child,
                NonFinalizedWriteMessage::MiningCandidate { block, rsp_tx } => {
                    let candidate = read::difficulty::mining_candidate_chain_info(
                        non_finalized_state,
                        &finalized_state.db,
                        &block,
                    );

                    let chain_info = match candidate {
                        Ok((chain_info, trees)) => {
                            candidate_trees = Some(trees);
                            Some(chain_info)
                        }
                        Err(error) => {
                            tracing::debug!(?error, "block can't be used for early mining work");
                            None
                        }
                    };

                    let _ = rsp_tx.send(chain_info);
                    continue;
                }
                NonFinalizedWriteMessage::Invalidate { hash, rsp_tx } => {
                    tracing::info!(?hash, "invalidating a block in the non-finalized state");
                    let result = non_finalized_state.invalidate_block(hash);
                    forget_evicted_blocks(non_finalized_state, non_finalized_rejected_sender);
                    update_latest_chain_channels(
                        non_finalized_state,
                        &finalized_state.db,
                        chain_tip_sender,
                        non_finalized_state_sender,
                        backup_dir_path.as_deref(),
                    );
                    let _ = rsp_tx.send(result);
                    continue;
                }
                NonFinalizedWriteMessage::Reconsider { hash, rsp_tx } => {
                    tracing::info!(?hash, "reconsidering a block in the non-finalized state");
                    let result = non_finalized_state.reconsider_block(hash, &finalized_state.db);
                    forget_evicted_blocks(non_finalized_state, non_finalized_rejected_sender);
                    update_latest_chain_channels(
                        non_finalized_state,
                        &finalized_state.db,
                        chain_tip_sender,
                        non_finalized_state_sender,
                        backup_dir_path.as_deref(),
                    );
                    // The blocks are reported after readers can see them, so a request that waits
                    // for one of their outputs finds it.
                    for &hash in result.iter().flatten() {
                        // A copy of the block that arrived while it was invalidated was refused.
                        // That no longer holds for the blocks above it.
                        parent_error_map.shift_remove(&hash);

                        if let Some(height) = non_finalized_state.any_height_by_hash(hash) {
                            // If the receiver was dropped, the state service is shutting down.
                            let _ = non_finalized_rejected_sender
                                .send(NonFinalizedWriteOutcome::Reconsidered(hash, height));
                        }
                    }
                    let _ = rsp_tx.send(result);
                    continue;
                }
                // Adapted from zakura-core/zakura#1117
                // (https://github.com/zakura-core/zakura/pull/1117).
                NonFinalizedWriteMessage::Precious { hash, rsp_tx } => {
                    // A caller that timed out has been told the request failed, so applying
                    // it later would change the best tip behind the caller's back.
                    if rsp_tx.is_closed() {
                        tracing::debug!(?hash, "skipping an abandoned precious block request");
                        continue;
                    }

                    tracing::info!(?hash, "preferring a block in the non-finalized state");
                    let best_tip = non_finalized_state.best_tip();
                    let result = non_finalized_state.precious_block(hash, &finalized_state.db);

                    // Publish a new best tip before answering, so the caller reads it next. A
                    // call that keeps the best tip has nothing new to publish.
                    if non_finalized_state.best_tip() != best_tip {
                        update_latest_chain_channels(
                            non_finalized_state,
                            &finalized_state.db,
                            chain_tip_sender,
                            non_finalized_state_sender,
                            backup_dir_path.as_deref(),
                        );
                    }
                    let _ = rsp_tx.send(result);
                    continue;
                }
            };

            let child_hash = queued_child.hash;
            let parent_hash = queued_child.block.header.previous_block_hash;
            let parent_error = parent_error_map.get(&parent_hash);

            // A commit replaces the chain that it extends. The published snapshot can hold the
            // last reference to that chain. Once the best chain is at the reorg limit, the state
            // holds it instead, because finalizing a block after each commit copies the chain.
            // Freeing a chain or a block takes time proportional to its indexes, so what this
            // commit replaces is kept until its caller has the response.
            let replaced_snapshot = non_finalized_state_sender.borrow().clone();
            let replaced_chain = non_finalized_state.best_chain().cloned();
            let mut replaced_proposal = None;

            // If the parent block was marked as rejected, also reject all its children.
            //
            // At this point, we know that all the block's descendants
            // are invalid, because we checked all the consensus rules before
            // committing the failing ancestor block to the non-finalized state.
            //
            // The children are served by other peers, which often queue them before
            // the parent arrives, so they get a distinct error that doesn't carry the
            // parent's misbehaviour score.
            let result = if let Some(parent_error) = parent_error {
                Err(parent_error.for_descendant(parent_hash))
            } else if let Some(contextual) = contextual {
                // The block was validated as a proposal, so only apply it to its parent chain.
                candidate_trees = None;
                non_finalized_state
                    .commit_prevalidated_contextual(*contextual, &finalized_state.db)
                    .map(|replaced| replaced_proposal = replaced)
            } else {
                tracing::trace!(?child_hash, "validating queued child");
                // A commit is the only use for a candidate's trees: they are for its own block,
                // and any other block's commit changes the tip they were computed from.
                non_finalized_state.precomputed_trees = candidate_trees.take();
                let result = validate_and_commit_non_finalized(
                    &finalized_state.db,
                    non_finalized_state,
                    queued_child,
                );
                non_finalized_state.precomputed_trees = None;
                result
            };

            // TODO: fix the test timing bugs that require the result to be sent
            //       after `update_latest_chain_channels()`,
            //       and send the result on rsp_tx here

            if let Err(ref error) = result {
                if non_finalized_state.any_chain_contains(&child_hash) {
                    // A copy of a block can arrive while that block is being reconsidered. A
                    // chain has the block, so the copy's error says nothing about the block or
                    // its descendants, and the state service must go on treating it as sent.
                    let _ = non_finalized_rejected_sender
                        .send(NonFinalizedWriteOutcome::Committed(child_hash));
                } else {
                    // If the block is invalid, mark any descendant blocks as rejected.
                    parent_error_map.insert(child_hash, error.clone());

                    // Make sure the error map doesn't get too big.
                    if parent_error_map.len() > PARENT_ERROR_MAP_LIMIT {
                        // We only add one hash at a time, so we only need to remove one extra here.
                        parent_error_map.shift_remove_index(0);
                    }

                    // Signal the StateService to drop this hash from
                    // `non_finalized_block_write_sent_hashes`, so a subsequent
                    // re-delivery of a block at the same hash is not short-circuited
                    // as a "duplicate" against a rejected variant that never reached
                    // any chain.
                    //
                    // If the receiver was dropped (the StateService is shutting
                    // down), ignore the error: the lockout cannot matter once the
                    // service exits.
                    let _ = non_finalized_rejected_sender
                        .send(NonFinalizedWriteOutcome::Rejected(child_hash));
                }

                // Update the caller with the error.
                let _ = rsp_tx.send(result.map(|()| child_hash).map_err(Into::into));

                // Skip the things we only need to do for successfully committed blocks
                continue;
            }

            // A successfully committed block supersedes any contextual error
            // recorded for a different block body with the same header hash.
            parent_error_map.shift_remove(&child_hash);

            forget_evicted_blocks(non_finalized_state, non_finalized_rejected_sender);

            // Committing blocks to the finalized state keeps the same chain,
            // so we can update the chain seen by the rest of the application now.
            //
            // TODO: if this causes state request errors due to chain conflicts,
            //       fix the `service::read` bugs,
            //       or do the channel update after the finalized state commit
            let tip_block_height = update_latest_chain_channels(
                non_finalized_state,
                &finalized_state.db,
                chain_tip_sender,
                non_finalized_state_sender,
                backup_dir_path.as_deref(),
            )
            .expect("just successfully inserted a non-finalized block above");

            // Readers can now find the block's outputs in the published state, so the state
            // service doesn't need its own copies.
            let _ =
                non_finalized_rejected_sender.send(NonFinalizedWriteOutcome::Committed(child_hash));

            // Update the caller with the result.
            let _ = rsp_tx.send(result.map(|()| child_hash).map_err(Into::into));
            drop((replaced_snapshot, replaced_chain, replaced_proposal));

            // A prepared chain that the best chain has passed can't be used any more.
            non_finalized_state.drop_passed_prepared_chain();

            finalize_root_blocks_and_forget_evicted(
                finalized_state,
                non_finalized_state,
                &mut prev_finalized_note_commitment_trees,
                non_finalized_rejected_sender,
                chain_tip_sender,
                non_finalized_state_sender,
                backup_dir_path.as_deref(),
            );

            // Update the metrics if semantic and contextual validation passes
            //
            // TODO: split this out into a function?
            metrics::counter!("state.full_verifier.committed.block.count").increment(1);
            metrics::counter!("zcash.chain.verified.block.total").increment(1);

            metrics::gauge!("state.full_verifier.committed.block.height")
                .set(tip_block_height.0 as f64);

            // This height gauge is updated for both fully verified and checkpoint blocks.
            // These updates can't conflict, because this block write task makes sure that blocks
            // are committed in order.
            metrics::gauge!("zcash.chain.verified.block.height").set(tip_block_height.0 as f64);

            tracing::trace!("finished processing queued block");
        }

        // We're finished receiving non-finalized blocks from the state, and
        // done writing to the finalized state, so we can force it to shut down.
        finalized_state.db.shutdown(true);
        std::mem::drop(self.finalized_state);
    }
}

#[cfg(test)]
mod tests;
