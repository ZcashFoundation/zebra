//! What the block sync engine asks of the network.
//!
//! The engine only uses [`SyncNet`]. [`PeerSetNet`] answers it with Zebra's peer set.

use std::{fmt, future::Future, sync::Arc, time::Duration};

use futures::future::BoxFuture;
use tokio::{sync::mpsc, time::timeout};
use tower::{Service, ServiceExt};

use zebra_chain::block::{self, Block};
use zebra_network as zn;

use crate::BoxError;

#[cfg(test)]
mod tests;

/// Items that a peer sent, and the peer, if it is known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Got<T, S> {
    /// The items.
    pub items: Vec<T>,
    /// The peer.
    pub from: Option<S>,
}

/// The network, as the block sync engine uses it.
///
/// Every call ends, also if no peer answers it.
pub trait SyncNet: Clone + Send + 'static {
    /// Identifies a peer that sent something.
    type Sender: Clone + Eq + fmt::Debug + Send + Sync + 'static;

    /// Asks one peer for the headers after the first hash of `locator` that it has, up to and
    /// including `stop`.
    ///
    /// Calls that are open at the same time go to different peers, if there are enough.
    fn headers(
        &self,
        locator: Vec<block::Hash>,
        stop: Option<block::Hash>,
    ) -> BoxFuture<'static, Result<Got<Arc<block::Header>, Self::Sender>, BoxError>>;

    /// Asks one peer for the blocks with these hashes, if possible not one in `avoid`.
    ///
    /// The answer can be in another order, and a part of the blocks. Its bodies aren't checked.
    fn blocks(
        &self,
        hashes: Arc<[block::Hash]>,
        avoid: Vec<Self::Sender>,
    ) -> BoxFuture<'static, Result<Got<Arc<Block>, Self::Sender>, BoxError>>;

    /// Reports that `sender` sent a forged body.
    fn blame(&self, sender: Self::Sender);

    /// Returns how many blocks to ask for in one call, if the latest blocks have a mean size of
    /// `mean_block_bytes`. The size is `None` until enough of them are known.
    fn call_size(&self, mean_block_bytes: Option<u64>) -> u32;

    /// Returns how many calls for blocks can be open at once.
    fn open_calls(&self) -> u32;
}

/// How long a peer has to answer a header request.
///
/// Longer than the connection's own response timeout plus the peer set's wait
/// for a busy serving peer, so a silent peer fails inside the peer set, where
/// it counts toward the peer's stall threshold, before this call gives up on
/// the request and drops it. A dropped request doesn't count as a stall.
pub const HEADERS_CALL_TIMEOUT: Duration = Duration::from_secs(26);

const _: () = assert!(
    HEADERS_CALL_TIMEOUT.as_millis()
        > zn::constants::REQUEST_TIMEOUT.as_millis()
            + zn::constants::FIND_BUSY_SERVING_PEER_WAIT_TIMEOUT.as_millis(),
    "a silent peer must time out inside the peer set first"
);

/// How long a call for blocks can take, including the wait for a free peer. The same as a block
/// download of [`ChainSync`](crate::components::ChainSync), with its retries.
pub const BLOCKS_CALL_TIMEOUT: Duration = zn::constants::REQUEST_TIMEOUT.saturating_mul(4);

/// How many bytes of blocks to ask for in one call.
///
/// A peer sends about 1 MB of blocks in one answer at most, and an incomplete answer is lost. So a
/// call asks for a bit less.
const CALL_BYTES: u64 = 800_000;

/// The most blocks in one call. Zebra peers ignore the hashes after these.
const MAX_CALL_BLOCKS: u64 = zn::constants::GETDATA_MAX_BLOCK_COUNT as u64;

/// The misbehavior score for a forged body, which an honest peer never sends.
const FORGED_BODY_SCORE: u32 = 100;

/// [`SyncNet`] on Zebra's peer set.
///
/// The peer set chooses the peer of each request, so this ignores the peers to avoid. But it skips
/// the peers that failed to send a block, when that block is asked for alone.
#[derive(Clone, Debug)]
pub struct PeerSetNet<ZN> {
    peers: ZN,
    misbehavior: mpsc::Sender<zn::MisbehaviorReport>,
    open_calls: u32,
}

impl<ZN> PeerSetNet<ZN> {
    /// Returns a network that sends requests to `peers`, at most `open_calls` for blocks at once,
    /// and reports forged bodies to `misbehavior`.
    pub fn new(
        peers: ZN,
        misbehavior: mpsc::Sender<zn::MisbehaviorReport>,
        open_calls: usize,
    ) -> Self {
        Self {
            peers,
            misbehavior,
            open_calls: u32::try_from(open_calls).unwrap_or(u32::MAX).max(1),
        }
    }
}

impl<ZN> SyncNet for PeerSetNet<ZN>
where
    ZN: Service<zn::Request, Response = zn::Response, Error = BoxError> + Clone + Send + 'static,
    ZN::Future: Send + 'static,
{
    type Sender = zn::PeerSocketAddr;

    fn headers(
        &self,
        locator: Vec<block::Hash>,
        stop: Option<block::Hash>,
    ) -> BoxFuture<'static, Result<Got<Arc<block::Header>, Self::Sender>, BoxError>> {
        let call = self.call(
            zn::Request::FindHeaders {
                known_blocks: locator,
                stop,
            },
            HEADERS_CALL_TIMEOUT,
        );

        Box::pin(async move {
            match call.await? {
                zn::Response::BlockHeaders(headers) => Ok(Got {
                    items: headers.into_iter().map(|counted| counted.header).collect(),
                    // The answer doesn't say which peer it is from.
                    from: None,
                }),
                response => Err(format!("unexpected answer to FindHeaders: {response}").into()),
            }
        })
    }

    fn blocks(
        &self,
        hashes: Arc<[block::Hash]>,
        _avoid: Vec<Self::Sender>,
    ) -> BoxFuture<'static, Result<Got<Arc<Block>, Self::Sender>, BoxError>> {
        let request = match &hashes[..] {
            // Waits for a peer that might have the block. The other request only waits for a peer.
            [hash] => zn::Request::BlockDownload {
                hash: *hash,
                advertiser: None,
            },
            hashes => zn::Request::BlocksByHash(hashes.iter().copied().collect()),
        };
        let call = self.call(request, BLOCKS_CALL_TIMEOUT);

        Box::pin(async move {
            match call.await? {
                // The engine checks every body, so it handles both answers in the same way.
                zn::Response::Blocks(blocks) | zn::Response::EarlyBlocks(blocks) => {
                    let available: Vec<_> = blocks
                        .into_iter()
                        .filter_map(|block| block.available())
                        .collect();

                    Ok(Got {
                        from: available.iter().find_map(|(_, sender)| *sender),
                        items: available.into_iter().map(|(block, _)| block).collect(),
                    })
                }
                response => Err(format!("unexpected answer to a block request: {response}").into()),
            }
        })
    }

    fn blame(&self, sender: Self::Sender) {
        // If the queue is full, the report is lost. The peer is reported again if it goes on.
        let _ = self.misbehavior.try_send(zn::MisbehaviorReport::new(
            sender,
            FORGED_BODY_SCORE,
            "a block's transactions did not match its header",
        ));
    }

    fn call_size(&self, mean_block_bytes: Option<u64>) -> u32 {
        let blocks = mean_block_bytes.map_or(1, |mean| CALL_BYTES / mean.max(1));

        // At most 16, so the cast is exact.
        blocks.clamp(1, MAX_CALL_BLOCKS) as u32
    }

    fn open_calls(&self) -> u32 {
        self.open_calls
    }
}

impl<ZN> PeerSetNet<ZN>
where
    ZN: Service<zn::Request, Response = zn::Response, Error = BoxError> + Clone + Send + 'static,
    ZN::Future: Send + 'static,
{
    /// Sends `request` to a peer, and waits until `limit` for a free peer and its answer.
    fn call(
        &self,
        request: zn::Request,
        limit: Duration,
    ) -> impl Future<Output = Result<zn::Response, BoxError>> + Send + 'static {
        let peers = self.peers.clone();

        async move { timeout(limit, peers.oneshot(request)).await? }
    }
}
