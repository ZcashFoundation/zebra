//! Downloads the blocks above the last checkpoint, up to the tip.
//!
//! No checkpoint pins these blocks, so the header chain can change, and the verifier checks them in
//! full. Before it gets a block, the engine checks that the header commits to the whole body. So if
//! the verifier rejects the block, it is the block that is wrong, and not only the copy that a peer
//! sent. Then its header is of no use, and the engine leaves that branch.
//!
//! The header commits to the chain below the block too, so the check needs the state to have the
//! parent. That is why [`DEPTH`] is one.

use tokio::{
    task::spawn_blocking,
    time::{sleep, timeout},
};
use tower::{Service, ServiceExt};

use zebra_chain::{block, chain_tip::ChainTip};
use zebra_state as zs;

use super::{
    header_line, is_held,
    net::SyncNet,
    pipeline::{Bound, Checked, Rules},
    read_until_ok, Engine, Line, ReadState, MAX_LINE, STATE_TIMEOUT,
};
use crate::BoxError;

/// How many blocks are with the verifier at once.
pub const DEPTH: u32 = 1;

/// The most memory for the bodies that are held or asked for.
const WINDOW: u64 = 128 * 1024 * 1024;

/// The node becomes close to the tip when it has at most this many blocks to commit.
const CLOSE_LAG: u32 = 20;

/// The node stays close to the tip until it has more than this many blocks to commit.
///
/// The gap between the two keeps a node at about [`CLOSE_LAG`] from changing again and again, because
/// its users start and stop work at each change.
const FAR_LAG: u32 = 40;

/// Downloads and commits blocks above the last checkpoint, and never returns.
///
/// The last checkpoint must be in the state.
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
        careful: true,
        window: WINDOW,
        out_blocks: DEPTH,
        // The number of blocks is the limit.
        out_bytes: WINDOW,
        open_calls: engine.net.open_calls(),
    };
    let state = engine.state.clone();
    let restart_headers = engine.restart_headers.clone();

    let line = move |rejected: Vec<block::Hash>| {
        let (state, restart_headers) = (state.clone(), restart_headers.clone());
        async move {
            for hash in rejected {
                reject_header(state.clone(), hash).await;
                // The header task can be waiting for blocks above the headers that are gone now.
                restart_headers.send_replace(());
            }
            read_until_ok(move || read_line(state.clone())).await
        }
    };
    engine.run(rules, line, None).await
}

/// Reads the header chain from the first block on it that no chain of the state has.
///
/// After a fork, the state can have the first blocks of the new branch already, and the other ones
/// start below the state's tip.
async fn read_line<S>(state: S) -> Result<Line, BoxError>
where
    S: Service<zs::Request, Response = zs::Response, Error = BoxError> + Clone,
{
    let (mut first, mut hashes) = header_line(state.clone(), MAX_LINE).await?;

    let mut held = 0;
    for hash in &hashes {
        if !is_held(state.clone(), *hash).await? {
            break;
        }
        held += 1;
        first = first.next()?;
    }
    hashes.drain(..held);

    Ok(Line {
        first,
        hashes,
        lowest_range_end: first,
    })
}

/// Cuts the header chain at the header with `hash`, because its block isn't acceptable.
async fn reject_header<S>(state: S, hash: block::Hash)
where
    S: Service<zs::Request, Response = zs::Response, Error = BoxError> + Clone,
{
    loop {
        let call = state.clone().oneshot(zs::Request::RejectHeader(hash));
        let error: BoxError = match timeout(STATE_TIMEOUT, call).await {
            Ok(Ok(_rejected)) => {
                info!(?hash, "left the branch of a block that isn't acceptable");
                return;
            }
            Ok(Err(error)) => error,
            Err(elapsed) => elapsed.into(),
        };

        if !matches!(error.downcast_ref(), Some(zs::RejectHeaderError::QueueFull)) {
            // The block is asked for again, because its header is still on the line.
            warn!(?hash, ?error, "could not reject the header of a block");
            return;
        }
        sleep(super::LINE_RETRY_DELAY).await;
    }
}

/// Checks that the header of `bound` commits to all of its body, and to the chain below it.
pub(super) async fn check_commitments<P>(read_state: ReadState, bound: Bound<P>) -> Checked {
    let Bound { height, block, .. } = bound;
    let header = block.header.clone();

    // This hashes all the signatures and proofs of the block.
    let Ok(auth_data_root) = spawn_blocking(move || block.auth_data_root()).await else {
        // Zebra is shutting down.
        return Checked::ParentUnknown;
    };
    let call = read_state.oneshot(zs::ReadRequest::CheckParentBlockCommitments {
        header,
        height,
        auth_data_root,
    });

    let error: BoxError = match timeout(STATE_TIMEOUT, call).await {
        Ok(Ok(zs::ReadResponse::ParentBlockCommitments(answer))) => {
            return match answer {
                zs::BlockCommitments::Valid => Checked::Valid,
                zs::BlockCommitments::Mismatch => Checked::Mismatch,
                zs::BlockCommitments::ParentUnknown => Checked::ParentUnknown,
                zs::BlockCommitments::BeforeNu5 => Checked::BeforeNu5,
            }
        }
        Ok(Ok(response)) => {
            unreachable!("unexpected response to CheckParentBlockCommitments: {response:?}")
        }
        Ok(Err(error)) => error,
        Err(elapsed) => elapsed.into(),
    };

    // Nothing is known about the block, so check it again later.
    debug!(?height, ?error, "could not check a block's commitments");
    Checked::ParentUnknown
}

/// Returns whether the node is close to the tip, if it has `lag` verified headers without a
/// committed block.
///
/// `was_close` is the last answer. `quiet` says whether the peers have no other headers. Only
/// verified headers count, so a peer can't end this without doing the work for a block. And a block
/// that nobody has doesn't end it either: the other nodes are at the same tip.
pub(super) fn is_close_to_tip(was_close: bool, lag: u32, quiet: bool) -> bool {
    if was_close {
        lag <= FAR_LAG
    } else {
        quiet && lag <= CLOSE_LAG
    }
}

#[cfg(test)]
mod tests {
    use super::{is_close_to_tip, CLOSE_LAG, FAR_LAG};

    #[test]
    fn close_to_tip_has_a_gap_between_start_and_end() {
        for (was_close, lag, quiet, is_close) in [
            (false, 0, false, false),
            (false, CLOSE_LAG, true, true),
            (false, CLOSE_LAG + 1, true, false),
            (true, CLOSE_LAG + 1, false, true),
            (true, FAR_LAG, true, true),
            (true, FAR_LAG + 1, true, false),
        ] {
            assert_eq!(
                is_close_to_tip(was_close, lag, quiet),
                is_close,
                "{was_close} {lag} {quiet}"
            );
        }
    }
}
