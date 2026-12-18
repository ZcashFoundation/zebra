//! Tracks peers that consistently return failed `FindBlocks` or `FindHeaders`
//! responses, so the peer set can disconnect them.
//!
//! Successful responses, including empty ones, reset the per-peer counter.
//! Empty replies can be legitimate when a peer has no blocks beyond our locator.
//! Fair request routing prevents them from monopolizing discovery.
//! An explicit refusal leaves the counter unchanged.
//!
//! Only applies to `FindBlocks` and `FindHeaders`. An empty response to
//! `BlocksByHash`/`TransactionsById` is a legitimate "I don't have this
//! inventory" answer, so those don't feed the tracker.

use std::collections::HashMap;

use crate::{PeerSocketAddr, Response, SharedPeerError};

/// Consecutive failed `FindBlocks`/`FindHeaders` responses tolerated
/// before the peer set disconnects a peer.
pub(super) const FIND_RESPONSE_STALL_THRESHOLD: usize = 3;

/// How a completed discovery request changes the peer's stall count.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum StallOutcome {
    Stall,
    Clear,
}

impl StallOutcome {
    /// Neither a local clock estimate nor a peer's handshake height can prove
    /// that an empty reply at the remote tip is a stall.
    pub(super) fn from_find_response(result: &Result<Response, SharedPeerError>) -> Option<Self> {
        match result {
            Ok(Response::BlockHashes(_) | Response::BlockHeaders(_)) => Some(Self::Clear),
            Ok(_) => None,
            Err(error) if error.is_block_discovery_unsupported() => None,
            Err(_) => Some(Self::Stall),
        }
    }
}

#[derive(Default)]
pub(super) struct FindResponseStallTracker {
    counts: HashMap<PeerSocketAddr, usize>,
}

impl FindResponseStallTracker {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Records a stall for `addr`. Returns `true` once the peer reaches
    /// [`FIND_RESPONSE_STALL_THRESHOLD`] — the caller must then disconnect it.
    /// On threshold the entry is removed, so a reconnected peer starts fresh.
    pub(super) fn record_stall(&mut self, addr: PeerSocketAddr) -> bool {
        let count = self.counts.entry(addr).or_default();
        *count += 1;

        if *count >= FIND_RESPONSE_STALL_THRESHOLD {
            self.counts.remove(&addr);
            true
        } else {
            false
        }
    }

    /// Clears tracking for a peer that sent a successful response or disconnected.
    pub(super) fn clear(&mut self, addr: PeerSocketAddr) {
        self.counts.remove(&addr);
    }
}

#[cfg(test)]
mod tests;
