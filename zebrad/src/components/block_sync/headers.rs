//! Headers-first sync: validate and store the header chain before the bodies.
//!
//! [`HeaderSync`] downloads block headers from peers, checks their proof of
//! work with [`zebra_consensus::header::verify_headers`], and stores them with
//! [`zs::Request::CommitHeaders`], which also checks their difficulty and time
//! above the last checkpoint. The engine then downloads bodies only for stored
//! headers.
//!
//! # Below the last checkpoint
//!
//! The chain between two consecutive checkpoints is a span. Spans don't depend
//! on each other, so several of them download at once. A span is requested with the hash at its start and the checkpoint at
//! its end as the stop hash, and continued from its last header until it ends
//! exactly at that checkpoint. Each response's proof of work is checked as it
//! arrives, and the span starts again when a peer answers from its start. Only
//! a complete span is committed, in height order. So a bogus chain from a peer
//! costs at most one span in memory, and never reaches the state.
//!
//! # Above the last checkpoint
//!
//! The header chain is extended one response at a time from a locator over the
//! header chain. Each round asks a few peers at once, and stores the first new
//! headers. That goes on until no peer returns new headers, or the header chain
//! reaches the state's lookahead limit, [`zs::MAX_HEADER_LOOKAHEAD`] above the
//! final checkpoint or the finalized tip's reorg window. Then the task polls
//! again on a timer. A response that doesn't connect to the locator is dropped
//! without a penalty: an honest peer on another chain sends those.
//!
//! The state stores the headers of a response that fit below its limit. The
//! task keeps the others, and sends them to the state again until the limit has
//! moved up, before it asks its peers for more. So it asks for each response
//! once, and not again for each block that is committed.
//!
//! A response that forks below the header tip, but has less work than the
//! stored headers above the fork point, is continued from its last header over
//! more responses, so a fork deeper than one response can still replace the
//! stored headers once it has more work.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::Utc;
use color_eyre::eyre::{eyre, Report};
use futures::{
    stream::{self, FuturesUnordered, StreamExt},
    FutureExt,
};
use tokio::{
    sync::watch,
    task::JoinSet,
    time::{sleep, timeout, timeout_at},
};
use tower::{Service, ServiceExt};

use zebra_chain::{
    block::{self, Height},
    parameters::{checkpoint::list::CheckpointList, Network},
};
use zebra_consensus::header::verify_headers;
use zebra_state as zs;

use super::net::SyncNet;
use crate::BoxError;

#[cfg(test)]
mod tests;

/// The default number of checkpoint spans downloaded at the same time.
pub const DEFAULT_HEADER_SYNC_CONCURRENCY: usize = 8;

/// The most checkpoint spans one round downloads, so the task reads the
/// header tip again regularly.
pub const MAX_SPANS_PER_ROUND: usize = 64;

/// The most requests in a row that don't continue a checkpoint span, before its
/// headers are dropped, and it is downloaded again from its start.
pub const MAX_SPAN_FAILURES: usize = 12;

/// The most headers a peer returns in one response.
const MAX_HEADERS_PER_RESPONSE: usize = 160;

/// The most responses one round above the last checkpoint asks for, when each
/// response is full of headers the header chain already has.
///
/// The header locator holds the last checkpoint, so a peer on another branch
/// shares at most the stored headers above it, which the state keeps below
/// `MAX_BLOCK_REORG_HEIGHT + MAX_HEADER_LOOKAHEAD`.
//
// Both constants are small u32s, so they fit in a usize.
const MAX_KNOWN_RESPONSES: usize = (zs::MAX_BLOCK_REORG_HEIGHT as usize
    + zs::MAX_HEADER_LOOKAHEAD as usize)
    .div_ceil(MAX_HEADERS_PER_RESPONSE)
    + 1;

/// The most requests that continue one fork above the last checkpoint before
/// it is dropped: enough for [`zs::MAX_COMMIT_HEADERS`] headers, with retries.
pub const MAX_FORK_REQUESTS: usize = 32;

/// How many empty responses continuing one fork are retried before the fork is
/// treated as ended.
///
/// A continuation carries only the fork's last hash and can go to any peer.
/// Peers that don't have that hash can answer with no headers, so one empty
/// response doesn't show that the fork has ended.
pub const MAX_FORK_EMPTY_RESPONSES: usize = 3;

/// How long the task waits before it tries a failed checkpoint span again.
pub const SPAN_RETRY_DELAY: Duration = Duration::from_secs(1);

/// How long a state request can take.
pub const HEADER_STATE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long the task waits for new headers once a peer has none.
pub const HEADER_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// How many header calls one round above the last checkpoint sends at once, to
/// different peers if there are enough.
pub const HEADER_CALLS: usize = 3;

/// How long a round waits for the other answers after the first one.
pub const HEADER_ANSWER_GRACE: Duration = Duration::from_secs(5);

/// How long the task waits after a failed round.
pub const HEADER_RETRY_DELAY: Duration = Duration::from_secs(5);

/// How long the task waits before it sends headers to the state again, when the state has no
/// room for them below its lookahead limit: as long as when the state's queue is full.
pub const HEADER_LIMIT_RETRY_DELAY: Duration = QUEUE_FULL_DELAY;

/// The longest time that the task keeps headers that the state has no room for, before it asks
/// its peers again: as long as the block syncer makes no progress before it starts its round
/// again.
pub const HEADER_LIMIT_WAIT: Duration = super::pipeline::NO_PROGRESS;

/// How long the task waits before it sends headers to the state again, when the
/// state's queue for them is full.
pub const QUEUE_FULL_DELAY: Duration = Duration::from_secs(1);

/// The shortest time between two info logs of failed rounds. The others are
/// logged at debug.
pub const HEADER_FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// The log line when the header chain reaches a peer's tip.
pub const HEADER_SYNC_CAUGHT_UP: &str = "headers-first sync reached a peer's header tip";

/// What a round did.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Round {
    /// How many new headers it stored.
    pub stored: usize,
    /// Whether a peer has headers that are too far above the block chain to be stored.
    pub at_limit: bool,
    /// Whether at least one peer answered, and no answer had valid headers that the header chain
    /// follows. Headers that the node can't use are no news: those that don't connect, that are
    /// too far above the block chain, that the state refuses, or that are a branch without more
    /// work than the header chain. So a peer on a branch that lost can't keep a round from being
    /// quiet.
    ///
    /// One answer is enough, so a node with one peer can reach the tip. A peer that hides its
    /// headers can make a round quiet. The next round asks again.
    pub quiet: bool,
}

/// How far the header chain is.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct HeaderProgress {
    /// The tip of the header chain. The hash is there because the tip can move to another branch at
    /// the same height.
    pub tip: Option<(Height, block::Hash)>,
    /// Whether the latest round above the last checkpoint was [quiet](Round::quiet). Then the tip is
    /// likely the tip of the network's chain.
    pub quiet: bool,
}

impl Round {
    /// A round in which a peer answered without anything new.
    fn no_news() -> Self {
        Self {
            quiet: true,
            ..Self::default()
        }
    }

    /// A round that stored this many new headers.
    fn stored(stored: usize) -> Self {
        Self {
            stored,
            ..Self::default()
        }
    }
}

/// One checkpoint span: the headers after `start` up to and including `end`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Span {
    start: (Height, block::Hash),
    end: (Height, block::Hash),
}

impl Span {
    /// The number of headers in the span.
    fn len(&self) -> usize {
        // Span ends are above their starts, and heights fit in a usize.
        (self.end.0 .0 - self.start.0 .0) as usize
    }

    /// The height of the span's first header.
    fn first_height(&self) -> Height {
        Height(self.start.0 .0 + 1)
    }
}

/// Downloads, verifies and stores the header chain ahead of the block bodies.
///
/// See the [module docs](self).
pub struct HeaderSync<N, ZS> {
    network: Network,
    checkpoints: Arc<CheckpointList>,
    net: N,
    state: ZS,
    concurrency: usize,
    progress: watch::Sender<HeaderProgress>,
    /// The headers of the latest round that the state had no room for, in height order.
    unstored: Vec<Arc<block::Header>>,
}

impl<N, ZS> HeaderSync<N, ZS>
where
    N: SyncNet,
    ZS: Service<zs::Request, Response = zs::Response, Error = BoxError> + Send + Clone + 'static,
    ZS::Future: Send + 'static,
{
    /// Returns a header syncer for `network` that downloads up to `concurrency`
    /// checkpoint spans at a time from `net`, and stores them in `state`.
    ///
    /// Publishes to `progress` whenever the task reads or moves the header chain
    /// tip, and after each round.
    pub fn new(
        network: &Network,
        net: N,
        state: ZS,
        concurrency: usize,
        progress: watch::Sender<HeaderProgress>,
    ) -> Self {
        Self {
            network: network.clone(),
            checkpoints: network.checkpoint_list(),
            net,
            state,
            concurrency: concurrency.max(1),
            progress,
            unstored: Vec::new(),
        }
    }

    /// Records the header chain `tip` in the metrics and publishes it. A new tip
    /// ends a quiet time.
    fn publish_tip(&self, tip: (Height, block::Hash)) {
        metrics::gauge!("sync.headers.tip.height").set(f64::from(tip.0 .0));
        self.progress.send_if_modified(|progress| {
            let changed = progress.tip != Some(tip);
            if changed {
                *progress = HeaderProgress {
                    tip: Some(tip),
                    quiet: false,
                };
            }
            changed
        });
    }

    /// Runs headers-first sync until Zebra shuts down.
    ///
    /// A change of `restart` ends the current round or wait, and starts a new
    /// round.
    pub async fn run(mut self, mut restart: watch::Receiver<()>) {
        info!("starting headers-first sync");

        let mut last_failure_log: Option<Instant> = None;
        loop {
            let round = tokio::select! {
                biased;
                Ok(()) = restart.changed() => continue,
                round = self.sync_once() => round,
            };
            let quiet = round.as_ref().is_ok_and(|round| round.quiet);
            self.progress.send_if_modified(|progress| {
                std::mem::replace(&mut progress.quiet, quiet) != quiet
            });
            let wait = match round {
                // The state had no room for some of the round's headers. They fit when the limit
                // has moved up, and only then the task asks for more.
                Ok(Round { at_limit: true, .. }) => self.store_when_room().boxed(),
                Ok(Round { stored, .. }) if stored > 0 => continue,
                Ok(_) => sleep(HEADER_POLL_INTERVAL).boxed(),
                Err(error) => {
                    // No peer answering is expected, for example before the node has peers,
                    // so this is not an error report.
                    let now = Instant::now();
                    if last_failure_log.is_none_or(|last| {
                        now.saturating_duration_since(last) >= HEADER_FAILURE_LOG_INTERVAL
                    }) {
                        last_failure_log = Some(now);
                        info!("headers-first sync round failed, retrying: {error:#}");
                    } else {
                        debug!("headers-first sync round failed, retrying: {error:#}");
                    }
                    sleep(HEADER_RETRY_DELAY).boxed()
                }
            };

            tokio::select! {
                biased;
                Ok(()) = restart.changed() => {}
                () = wait => {}
            }
        }
    }

    /// Runs one round.
    pub async fn sync_once(&mut self) -> Result<Round, Report> {
        let Some(tip) = self.header_tip().await? else {
            // The engine commits the genesis block first.
            return Ok(Round::default());
        };

        self.publish_tip(tip);

        if tip.0 < self.checkpoints.max_height() {
            self.sync_checkpoint_spans(tip).await.map(Round::stored)
        } else {
            self.extend_header_tip().await
        }
    }

    /// The checkpoint spans above `tip`, at most [`MAX_SPANS_PER_ROUND`].
    fn spans_above(&self, tip: (Height, block::Hash)) -> Vec<Span> {
        let mut start = tip;
        let mut spans = Vec::new();

        for (height, hash) in self.checkpoints.iter_cloned() {
            if height <= start.0 {
                continue;
            }
            if spans.len() >= MAX_SPANS_PER_ROUND {
                break;
            }

            let span = Span {
                start,
                end: (height, hash),
            };
            spans.push(span);
            start = span.end;
        }

        spans
    }

    /// Downloads checkpoint spans above `tip` in parallel, and stores them in
    /// height order. Returns the number of new headers.
    ///
    /// A span that fails is tried again until it succeeds. It never ends the
    /// round, because then the spans after it would be downloaded twice.
    async fn sync_checkpoint_spans(&mut self, tip: (Height, block::Hash)) -> Result<usize, Report> {
        let spans = self.spans_above(tip);
        let net = self.net.clone();
        let network = self.network.clone();

        let mut fetched = stream::iter(spans)
            .map(move |span| {
                let net = net.clone();
                let network = network.clone();
                async move {
                    // Only this span is tried again, so the spans after it keep downloading.
                    loop {
                        match fetch_span(net.clone(), &network, span).await {
                            Ok(headers) => return (span, headers),
                            Err(error) => {
                                debug!(?error, "checkpoint span failed, retrying it");
                                sleep(SPAN_RETRY_DELAY).await;
                            }
                        }
                    }
                }
            })
            .buffered(self.concurrency);

        let mut added = 0;
        while let Some((span, headers)) = fetched.next().await {
            for chunk in headers.chunks(zs::MAX_COMMIT_HEADERS) {
                added += self.commit(chunk.to_vec()).await?.added;
            }

            debug!(end = ?span.end, "stored a checkpoint span of headers");
        }

        Ok(added)
    }

    /// Extends the header chain above the last checkpoint with one response
    /// from a peer.
    ///
    /// Asks [`HEADER_CALLS`] peers at once, so one that is slow, or that is
    /// behind, doesn't hide the headers of another one. The round ends with the
    /// first answer that has new headers.
    async fn extend_header_tip(&mut self) -> Result<Round, Report> {
        self.unstored.clear();

        let locator = match self.call_state(zs::Request::HeaderLocator).await? {
            zs::Response::HeaderLocator(locator) => locator,
            response => unreachable!("unexpected response to HeaderLocator: {response:?}"),
        };
        if locator.is_empty() {
            return Ok(Round::default());
        }
        let known_blocks: Vec<block::Hash> = locator.iter().map(|(_, hash)| *hash).collect();

        let mut calls: FuturesUnordered<_> = (0..HEADER_CALLS)
            .map(|_| request_headers(self.net.clone(), known_blocks.clone(), None))
            .collect();
        let mut deadline = None;
        let mut round = None;
        let mut last_error = None;
        loop {
            let answer = match deadline {
                Some(deadline) => timeout_at(deadline, calls.next()).await.ok().flatten(),
                None => calls.next().await,
            };
            let result = match answer {
                Some(Ok(headers)) => {
                    deadline
                        .get_or_insert_with(|| tokio::time::Instant::now() + HEADER_ANSWER_GRACE);
                    self.use_tip_headers(&locator, known_blocks.clone(), headers)
                        .await
                }
                Some(Err(error)) => Err(error),
                None => break,
            };

            match result {
                Ok(answer) if answer.stored > 0 => return Ok(answer),
                Ok(answer) => {
                    let round = round.get_or_insert(Round::no_news());
                    round.at_limit |= answer.at_limit;
                    round.quiet &= answer.quiet;
                }
                Err(error) => last_error = Some(error),
            }
        }

        match (round, last_error) {
            (Some(round), _) => Ok(round),
            (None, Some(error)) => Err(error),
            (None, None) => Ok(Round::default()),
        }
    }

    /// Stores the new ones of `headers`, the answer of a peer that was asked for
    /// the headers above `locator`, whose hashes are `known_blocks`.
    ///
    /// A full response of headers the header chain already has is continued
    /// from its last header, up to [`MAX_KNOWN_RESPONSES`] responses: a peer
    /// on a fork below the locator's recent hashes answers with the headers
    /// both chains share, and the fork starts above them.
    async fn use_tip_headers(
        &mut self,
        locator: &[(Height, block::Hash)],
        mut known_blocks: Vec<block::Hash>,
        mut headers: Vec<Arc<block::Header>>,
    ) -> Result<Round, Report> {
        let mut heights: HashMap<block::Hash, Height> = locator
            .iter()
            .map(|(height, hash)| (*hash, *height))
            .collect();
        // The last header of the previous full response the header chain already had.
        let mut shared: Option<block::Hash> = None;

        for _ in 0..MAX_KNOWN_RESPONSES {
            let Some(first) = headers.first() else {
                debug!(tip = ?locator[0], "{HEADER_SYNC_CAUGHT_UP}");
                return Ok(Round::no_news());
            };

            // A continuation must start at the last shared header, so a peer
            // can't spend the responses resending headers from lower down.
            if shared.is_some_and(|shared| first.previous_block_hash != shared) {
                debug!("dropping headers that don't continue the shared headers");
                return Ok(Round::no_news());
            }
            let Some(parent_height) = heights.get(&first.previous_block_hash) else {
                debug!("dropping headers that don't connect to the header chain locator");
                return Ok(Round::no_news());
            };
            let parent_height = *parent_height;

            // Equihash is the costly part, so only check the headers that the header chain
            // doesn't have.
            let known = self.count_known(&headers).await?;
            let Some(last) = headers.last().filter(|_| known == headers.len()) else {
                // The other checks use the heights, so the new headers must follow the known ones.
                if known > 0 && headers[known].previous_block_hash != headers[known - 1].hash() {
                    metrics::counter!("sync.headers.invalid.count").increment(1);
                    return Err(eyre!("a peer sent headers that don't link to each other"));
                }
                let first_height = height_above(parent_height, known)?;
                return self
                    .store_tip_headers(first_height, headers[known..].to_vec())
                    .await;
            };
            if headers.len() < MAX_HEADERS_PER_RESPONSE {
                debug!(tip = ?locator[0], "{HEADER_SYNC_CAUGHT_UP}");
                return Ok(Round::no_news());
            }

            // The peer shares all these headers, so a fork could start above them: continue from
            // the last one. Keep the locator after it, so a peer that doesn't have it still
            // answers from an intersection.
            let last = last.hash();
            heights.insert(last, height_above(parent_height, headers.len() - 1)?);
            known_blocks.insert(0, last);
            shared = Some(last);
            headers = request_headers(self.net.clone(), known_blocks.clone(), None).await?;
        }

        debug!("a peer only sent headers the header chain already has");
        Ok(Round::no_news())
    }

    /// How many of the first `headers` are on the header chain.
    async fn count_known(&mut self, headers: &[Arc<block::Header>]) -> Result<usize, Report> {
        let Some(first) = headers.first() else {
            return Ok(0);
        };

        let request = zs::Request::HeaderChainHashes {
            known_blocks: vec![first.previous_block_hash],
            // A peer sends at most 160 headers, so this fits in a u32.
            limit: headers.len() as u32,
        };
        let stored = match self.call_state(request).await? {
            zs::Response::HeaderChainHashes(stored) => {
                stored.map_or(Vec::new(), |(_, hashes)| hashes)
            }
            response => unreachable!("unexpected response to HeaderChainHashes: {response:?}"),
        };

        Ok(headers
            .iter()
            .zip(stored)
            .take_while(|(header, stored)| header.hash() == *stored)
            .count())
    }

    /// Verifies and stores `headers` from `first_height`, which the header chain
    /// doesn't have.
    async fn store_tip_headers(
        &mut self,
        first_height: Height,
        mut headers: Vec<Arc<block::Header>>,
    ) -> Result<Round, Report> {
        checked_hashes(&self.network, first_height, headers.clone()).await?;

        match self.commit(headers.clone()).await {
            Ok(committed) => {
                // The state only stores the headers that fit below its lookahead limit.
                let at_limit = committed.added < headers.len();
                if at_limit {
                    self.unstored = headers.split_off(committed.added);
                }

                Ok(Round {
                    at_limit,
                    ..Round::stored(committed.added)
                })
            }
            Err(error) => match error.downcast_ref::<zs::CommitHeadersError>() {
                Some(zs::CommitHeadersError::LessWork { fork_parent }) => {
                    let fork_parent = *fork_parent;
                    let added = self.extend_fork(fork_parent, first_height, headers).await?;
                    Ok(if added > 0 {
                        Round::stored(added)
                    } else {
                        Round::no_news()
                    })
                }
                Some(zs::CommitHeadersError::AboveLookahead { limit, .. }) => {
                    debug!(
                        ?limit,
                        "the header chain is at its lookahead limit, waiting for the block chain"
                    );
                    self.unstored = headers;
                    Ok(Round {
                        at_limit: true,
                        quiet: true,
                        ..Round::default()
                    })
                }
                Some(commit_error) if !commit_error.is_misbehavior() => {
                    debug!(?commit_error, "headers are not on the best header chain");
                    Ok(Round::no_news())
                }
                _ => Err(error),
            },
        }
    }

    /// Collects more of a fork whose first headers, `headers` from
    /// `first_height`, have less work than the stored headers above
    /// `fork_parent`, and stores it once it has more work.
    ///
    /// A response holds at most 160 headers, but a fork can replace more stored
    /// headers than that. So the fork is continued
    /// from its last header, and the whole fork is sent to the header writer
    /// after each response, which compares its work with the stored headers
    /// above the fork point. The fork is dropped when peers have no more of it,
    /// after [`MAX_FORK_EMPTY_RESPONSES`] empty responses, or it reaches
    /// [`zs::MAX_COMMIT_HEADERS`] headers. Returns the number of
    /// new headers.
    async fn extend_fork(
        &mut self,
        fork_parent: Height,
        first_height: Height,
        mut headers: Vec<Arc<block::Header>>,
    ) -> Result<usize, Report> {
        let mut empty_responses = 0;
        for _ in 0..MAX_FORK_REQUESTS {
            if headers.len() >= zs::MAX_COMMIT_HEADERS {
                break;
            }
            let last = headers.last().expect("forks are never empty").hash();

            let mut response = match request_headers(self.net.clone(), vec![last], None).await {
                Ok(response) => response,
                Err(error) => {
                    debug!(?error, ?fork_parent, "fork header request failed");
                    continue;
                }
            };
            match response.first() {
                // The peer may not have the fork, so ask another one.
                None if empty_responses < MAX_FORK_EMPTY_RESPONSES => {
                    empty_responses += 1;
                    continue;
                }
                // Several peers have no more of the fork.
                None => break,
                Some(first) if first.previous_block_hash != last => continue,
                Some(_) => {}
            }
            response.truncate(zs::MAX_COMMIT_HEADERS - headers.len());

            // The fork fits in a commit batch, so its length fits in a u32.
            let next_height = Height(first_height.0 + headers.len() as u32);
            checked_hashes(&self.network, next_height, response.clone()).await?;
            headers.extend(response);

            match self.commit(headers.clone()).await {
                Ok(committed) => return Ok(committed.added),
                Err(error) => match error.downcast_ref::<zs::CommitHeadersError>() {
                    Some(zs::CommitHeadersError::LessWork { .. }) => {}
                    Some(commit_error) if !commit_error.is_misbehavior() => {
                        debug!(
                            ?commit_error,
                            "fork headers are not on the best header chain"
                        );
                        return Ok(0);
                    }
                    _ => return Err(error),
                },
            }
        }

        debug!(
            ?fork_parent,
            fork_len = headers.len(),
            "dropping a fork that doesn't have more work than the header chain"
        );
        Ok(0)
    }

    /// Stores verified `headers`. Waits while the state's queue for them is full.
    ///
    /// The state refuses a whole batch if one of its blocks was rejected. Then
    /// this only stores the headers below that block.
    async fn commit(
        &mut self,
        mut headers: Vec<Arc<block::Header>>,
    ) -> Result<zs::HeadersCommitted, Report> {
        let committed = loop {
            let request = zs::Request::CommitHeaders(headers.clone());
            match self.call_state(request).await {
                Ok(zs::Response::HeadersCommitted(committed)) => break committed,
                Ok(response) => unreachable!("unexpected response to CommitHeaders: {response:?}"),
                Err(error) => match error.downcast_ref() {
                    Some(zs::CommitHeadersError::QueueFull) => sleep(QUEUE_FULL_DELAY).await,
                    Some(zs::CommitHeadersError::Rejected { hash, .. }) => {
                        let below = headers
                            .iter()
                            .take_while(|header| header.hash() != *hash)
                            .count();
                        if below == 0 || below == headers.len() {
                            return Err(error);
                        }
                        headers.truncate(below);
                    }
                    _ => return Err(error),
                },
            }
        };

        // A batch has at most `MAX_COMMIT_HEADERS` headers, so the count fits in a u64.
        metrics::counter!("sync.headers.committed.count").increment(committed.added as u64);
        self.publish_tip(committed.tip);
        if committed.reorged {
            metrics::counter!("sync.headers.reorg.count").increment(1);
        }

        Ok(committed)
    }

    /// Sends the headers that the state had no room for again, every
    /// [`HEADER_LIMIT_RETRY_DELAY`], until the state has stored them, or refuses them for another
    /// reason. Gives up after [`HEADER_LIMIT_WAIT`]. Then the next round asks the peers again.
    ///
    /// The state has room when its lookahead limit has moved up. The task doesn't wait for blocks
    /// to know that. The limit follows the finalized tip, which the state moves after it has
    /// published the best chain tip of a block. And the block chain stops at the header tip, which
    /// can be any number of blocks away when the wait starts.
    async fn store_when_room(&mut self) {
        let stored = async {
            loop {
                sleep(HEADER_LIMIT_RETRY_DELAY).await;

                match self.commit(self.unstored.clone()).await {
                    // The header chain already has the headers that are left.
                    Ok(committed) if committed.added == 0 => self.unstored.clear(),
                    Ok(committed) => {
                        let stored = committed.added.min(self.unstored.len());
                        self.unstored.drain(..stored);
                    }
                    Err(error) => match error.downcast_ref() {
                        Some(zs::CommitHeadersError::AboveLookahead { .. }) => {}
                        _ => {
                            debug!(?error, "the state refused headers that it had no room for");
                            self.unstored.clear();
                        }
                    },
                }

                if self.unstored.is_empty() {
                    return;
                }
            }
        };

        // Whatever the state answers, the task asks its peers again after this time.
        let _ = timeout(HEADER_LIMIT_WAIT, stored).await;
    }

    /// The header chain tip.
    async fn header_tip(&mut self) -> Result<Option<(Height, block::Hash)>, Report> {
        match self.call_state(zs::Request::HeaderTip).await? {
            zs::Response::HeaderTip(tip) => Ok(tip),
            response => unreachable!("unexpected response to HeaderTip: {response:?}"),
        }
    }

    /// Calls the state with a timeout.
    ///
    /// A [`zs::CommitHeadersError`] stays downcastable from the returned report.
    async fn call_state(&mut self, request: zs::Request) -> Result<zs::Response, Report> {
        let call = self.state.clone().oneshot(request).boxed();
        timeout(HEADER_STATE_TIMEOUT, call)
            .await
            .map_err(|_| eyre!("the state didn't answer a header request in time"))?
            .map_err(|error| match error.downcast::<zs::CommitHeadersError>() {
                Ok(commit_error) => Report::new(*commit_error),
                Err(error) => eyre!(error),
            })
    }
}

/// The height of the header with this `index` in a batch above `parent`.
fn height_above(parent: Height, index: usize) -> Result<Height, Report> {
    u32::try_from(index)
        .ok()
        .and_then(|index| parent.0.checked_add(index)?.checked_add(1))
        .map(Height)
        .filter(|height| *height <= Height::MAX)
        .ok_or_else(|| eyre!("headers above the maximum height"))
}

/// Downloads the headers of `span`, continuing from its last header with any
/// peer, until it ends exactly at the span's checkpoint.
///
/// Each response's proof of work is checked before it extends the span. Each
/// request also carries the span's start, so a peer that doesn't have the
/// span's last header answers from the start, and the span starts again from
/// that answer once it is verified. So one bogus response can't stop honest
/// peers from completing the span, and an invalid one can't erase its
/// progress.
async fn fetch_span(
    net: impl SyncNet,
    network: &Network,
    span: Span,
) -> Result<Vec<Arc<block::Header>>, Report> {
    let mut headers: Vec<Arc<block::Header>> = Vec::with_capacity(span.len());
    let mut last = span.start.1;
    let mut failures = 0;

    while failures < MAX_SPAN_FAILURES {
        // Reset below if the response continues the span.
        failures += 1;

        let mut known_blocks = vec![last];
        if last != span.start.1 {
            known_blocks.push(span.start.1);
        }

        let response = match request_headers(net.clone(), known_blocks, Some(span.end.1)).await {
            Ok(response) => response,
            Err(error) => {
                debug!(?error, ?span, "header request failed, asking another peer");
                continue;
            }
        };

        // Whether the response starts again from the span's start. Nothing is
        // dropped until the response is verified, so an invalid response can't
        // erase the span's progress.
        let restart = match response.first() {
            None => continue,
            Some(first) if first.previous_block_hash == last => false,
            // The peer doesn't have the span's last header, so either one of
            // the earlier responses is on another chain, or this one is.
            Some(first) if first.previous_block_hash == span.start.1 => true,
            Some(_) => {
                // A peer that has neither hash answers from its genesis block,
                // or from its own chain.
                trace!(?span, "dropping headers that don't continue the span");
                continue;
            }
        };
        let base_len = if restart { 0 } else { headers.len() };

        if base_len + response.len() > span.len() {
            debug!(
                ?span,
                "dropping headers that run past the span's checkpoint"
            );
            metrics::counter!("sync.headers.invalid.count").increment(1);
            continue;
        }

        // The span is shorter than the gap between two checkpoints, so this fits in a u32.
        let first_height = Height(span.first_height().0 + base_len as u32);
        let hashes = match checked_hashes(network, first_height, response.clone()).await {
            Ok(hashes) => hashes,
            Err(error) => {
                debug!(
                    ?error,
                    ?span,
                    "dropping invalid headers, asking another peer"
                );
                continue;
            }
        };

        if restart {
            // Valid headers from the start that the span already has don't
            // show that it is on another chain, so they keep its progress.
            if hashes.len() <= headers.len()
                && hashes
                    .iter()
                    .zip(&headers)
                    .all(|(hash, header)| *hash == header.hash())
            {
                continue;
            }

            debug!(
                ?span,
                "a peer answered from the span's start, starting it again"
            );
            headers.clear();
        } else {
            failures = 0;
        }

        last = *hashes.last().expect("the response is not empty");
        headers.extend(response);

        if headers.len() == span.len() {
            if last == span.end.1 {
                return Ok(headers);
            }

            metrics::counter!("sync.headers.invalid.count").increment(1);
            return Err(eyre!("the headers of {span:?} don't end at its checkpoint"));
        }
    }

    Err(eyre!(
        "no peer continued the checkpoint span {span:?} in {MAX_SPAN_FAILURES} requests"
    ))
}

/// Checks `headers`, which start at `first_height`, and returns their hashes. Counts the headers
/// that their sender is to blame for.
async fn checked_hashes(
    network: &Network,
    first_height: Height,
    headers: Vec<Arc<block::Header>>,
) -> Result<Vec<block::Hash>, Report> {
    verify_headers(network, first_height, headers, Utc::now())
        .await
        .map_err(|error| {
            if error.is_misbehavior() {
                metrics::counter!("sync.headers.invalid.count").increment(1);
            }
            eyre!("a peer sent invalid headers: {error}")
        })
}

/// Requests the headers after the first of `known_blocks` that a peer has, up
/// to and including `stop`.
async fn request_headers(
    net: impl SyncNet,
    known_blocks: Vec<block::Hash>,
    stop: Option<block::Hash>,
) -> Result<Vec<Arc<block::Header>>, Report> {
    // # Correctness
    //
    // The caller polls several requests, and doesn't poll them while it stores
    // headers. A request that isn't polled can hold a place in the network's
    // queue without using it. So each request has its own task, which stops
    // when this future is dropped.
    let mut call = JoinSet::new();
    let request = net.headers(known_blocks, stop);
    call.spawn(async move { request.await.map_err(|error| eyre!(error)) });

    match call.join_next().await {
        Some(Ok(answer)) => answer,
        Some(Err(error)) => Err(error.into()),
        None => unreachable!("the set has a task until its result is taken"),
    }
}
