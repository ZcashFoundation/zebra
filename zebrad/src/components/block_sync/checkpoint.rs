//! Downloads the blocks up to the last checkpoint.
//!
//! The hashes of these blocks are pinned by the checkpoints, so many of them can be with the
//! verifier at once, and no answer can say that a header is of no use.

use std::{ops::Bound::Included, sync::Arc};

use tower::Service;

use zebra_chain::{
    block::{self, Height},
    chain_tip::ChainTip,
    parameters::checkpoint::list::CheckpointList,
};
use zebra_state as zs;

use super::{header_line, net::SyncNet, pipeline::Rules, read_until_ok, Engine, Line, MAX_LINE};
use crate::BoxError;

/// The most memory for the bodies that are held or asked for.
const WINDOW: u64 = 512 * 1024 * 1024;

/// The most blocks with the verifier at once. A checkpoint range has at most 400.
const OUT_BLOCKS: u32 = 1_024;

/// The most bytes of blocks with the verifier at once: enough for 2 checkpoint ranges.
const OUT_BYTES: u64 = 64 * 1024 * 1024;

/// Downloads and commits blocks until the last checkpoint is the best chain tip.
pub(super) async fn run<N, V, S, T>(engine: &mut Engine<N, V, S, T>)
where
    N: SyncNet,
    V: Service<zebra_consensus::Request, Response = block::Hash, Error = BoxError>
        + Clone
        + Send
        + 'static,
    V::Future: Send,
    S: Service<zs::Request, Response = zs::Response, Error = BoxError> + Clone + Send + 'static,
    S::Future: Send,
    T: ChainTip + Clone + Send + 'static,
{
    let rules = Rules {
        careful: false,
        window: WINDOW,
        out_blocks: OUT_BLOCKS,
        out_bytes: OUT_BYTES,
        open_calls: engine.net.open_calls(),
    };
    let state = engine.state.clone();
    let checkpoints = engine.network.checkpoint_list();
    let last = engine.max_checkpoint_height;

    // The rules above never reject a header.
    let line = move |_rejected| {
        let (state, checkpoints) = (state.clone(), checkpoints.clone());
        read_until_ok(move || read_line(state.clone(), checkpoints.clone(), last))
    };
    engine.run(rules, line, Some(last)).await
}

/// Reads the header chain above the state's tip, up to the `last` checkpoint.
async fn read_line<S>(
    state: S,
    checkpoints: Arc<CheckpointList>,
    last: Height,
) -> Result<Line, BoxError>
where
    S: Service<zs::Request, Response = zs::Response, Error = BoxError> + Clone,
{
    let (first, mut hashes) = header_line(state.clone(), MAX_LINE).await?;
    let lowest_range_end = checkpoints
        .min_height_in_range((Included(first), Included(last.max(first))))
        .unwrap_or(last);

    // Nothing in a checkpoint range commits before all of it has arrived, so the line needs all of
    // the lowest range.
    let lowest_range = (lowest_range_end.0 + 1).saturating_sub(first.0);
    let (first, hashes) = if lowest_range > MAX_LINE && hashes.len() == MAX_LINE as usize {
        header_line(state, lowest_range).await?
    } else {
        hashes.truncate((last.0 + 1).saturating_sub(first.0) as usize);
        (first, hashes)
    };

    Ok(Line {
        first,
        hashes,
        lowest_range_end,
    })
}
