//! The headers-first block sync engine.
//!
//! The engine verifies headers first, then downloads the bodies of verified headers. So a peer can't
//! make it download a block that no work was done for, and every body is matched to a header that
//! the node already has.
//!
//! ```text
//! peers ---- headers ---> [headers] --- verified ---> header chain, in the state
//!   |                                                      |
//!   |                                                      | the line: heights and hashes
//!   |                                                      v
//!   +------- bodies ----> [fetch], [bind] ----------> [pipeline] ---> block verifier, then state
//! ```
//!
//! - [`headers`] downloads the headers, checks their proof of work, and stores them.
//! - [`pipeline`] decides which block to ask for, hold or hand to the verifier next. It does no
//!   work itself: [`Engine::run`] does its steps and feeds the results back.
//! - [`net`] is what the engine asks of the network.
//! - [`checkpoint`] has the rules up to the last checkpoint.
//!
//! Two tasks do the work: one for the headers, and one that owns the pipeline. They share nothing
//! but channels.

use std::{future::Future, sync::Arc, time::Duration};

use color_eyre::eyre::{eyre, Report};
use futures::future::BoxFuture;
use tokio::{
    sync::watch,
    task::JoinSet,
    time::{sleep, sleep_until, timeout, Instant},
};
use tower::{Service, ServiceExt};

use zebra_chain::{
    block::{self, Block, Height},
    chain_tip::ChainTip,
    diagnostic::task::CheckForPanics,
    parameters::Network,
};
use zebra_state as zs;

use crate::{
    components::sync::{RestartReason, SyncDiagnostics, SyncStatus},
    BoxError,
};

pub mod bind;
pub mod checkpoint;
pub mod commit;
pub mod fetch;
pub mod headers;
pub mod net;
pub mod pipeline;

use commit::classify;
use fetch::{fetch, CallSizes, Fetched};
use headers::HeaderSync;
use net::SyncNet;
use pipeline::{Answer, Attempt, Pipeline, Rules, Step, Unit, NO_PROGRESS, RETRY};

#[cfg(test)]
mod tests;

/// How long a state request can take.
const STATE_TIMEOUT: Duration = headers::HEADER_STATE_TIMEOUT;

/// How long to wait after a failed state request for the line.
const LINE_RETRY_DELAY: Duration = Duration::from_secs(1);

/// The most blocks on the line, unless the lowest checkpoint range is longer.
const MAX_LINE: u32 = 4_096;

/// The line is read again for new headers when it has fewer blocks than this.
const SHORT_LINE: usize = MAX_LINE as usize / 2;

/// How long to wait for the verifier's answer to one attempt.
///
/// The pipeline hands a block down again much sooner than this, so a late answer to an old attempt
/// is all that this loses.
const ANSWER_TIMEOUT: Duration = NO_PROGRESS.saturating_mul(4);

/// A part of the header chain, from the lowest block on it that the state doesn't have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    /// The height of the first hash.
    pub first: Height,
    /// The hashes, in height order.
    pub hashes: Vec<block::Hash>,
    /// The end of the range that the state needs next.
    pub lowest_range_end: Height,
}

/// The headers-first block sync engine. See the [module docs](self).
pub struct BlockSync<N, V, S, T> {
    network: Network,
    max_checkpoint_height: Height,
    net: N,
    verifier: V,
    state: S,
    chain_tip: T,
    close_to_tip: watch::Sender<bool>,
    diagnostics: watch::Sender<SyncDiagnostics>,
}

impl<N, V, S, T> BlockSync<N, V, S, T>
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
    /// Returns a block syncer for `network`, and a [`SyncStatus`] that says whether the node is
    /// close to the tip.
    ///
    /// `max_checkpoint_height` is the last height that `verifier` verifies with checkpoints.
    pub fn new(
        network: &Network,
        max_checkpoint_height: Height,
        net: N,
        verifier: V,
        state: S,
        chain_tip: T,
    ) -> (Self, SyncStatus) {
        let (diagnostics, diagnostics_receiver) = watch::channel(SyncDiagnostics::default());
        let (close_to_tip, close_to_tip_receiver) = watch::channel(false);
        let sync_status =
            SyncStatus::from_syncer(network, close_to_tip_receiver, diagnostics_receiver);

        let block_sync = Self {
            network: network.clone(),
            max_checkpoint_height,
            net,
            verifier,
            state,
            chain_tip,
            close_to_tip,
            diagnostics,
        };

        (block_sync, sync_status)
    }

    /// Syncs the chain, and keeps it synced.
    ///
    /// Only returns if the state or the header task fails.
    pub async fn sync(self) -> Result<(), Report> {
        let (header_tip_sender, header_tip) = watch::channel(None);
        let (restart_headers, restart) = watch::channel(());

        let header_sync = HeaderSync::new(
            &self.network,
            self.net.clone(),
            self.state.clone(),
            headers::DEFAULT_HEADER_SYNC_CONCURRENCY,
            header_tip_sender,
        );
        let mut engine = Engine {
            network: self.network,
            max_checkpoint_height: self.max_checkpoint_height,
            net: self.net,
            verifier: self.verifier,
            state: self.state,
            chain_tip: self.chain_tip,
            header_tip,
            restart_headers,
            _close_to_tip: self.close_to_tip,
            diagnostics: self.diagnostics,
        };

        // The first headers link to the genesis block.
        engine.commit_genesis().await?;

        // Dropping the set stops the task.
        let mut header_task = JoinSet::new();
        header_task.spawn(header_sync.run(engine.chain_tip.clone(), restart));

        tokio::select! {
            Some(result) = header_task.join_next() => {
                result?;
                Err(eyre!("the header task stopped"))
            }
            result = engine.sync_blocks() => result,
        }
    }
}

/// An event for the pipeline that isn't the end of a call for blocks.
enum Event {
    /// The line was read.
    Line(Line),
    /// The verifier answered an attempt.
    Answered { attempt: Attempt, answer: Answer },
    /// The state said whether it has a block.
    StateAnswered {
        height: Height,
        hash: block::Hash,
        held: bool,
    },
}

/// The part of the engine that downloads blocks and hands them to the verifier.
struct Engine<N, V, S, T> {
    network: Network,
    max_checkpoint_height: Height,
    net: N,
    verifier: V,
    state: S,
    chain_tip: T,
    header_tip: watch::Receiver<Option<(Height, block::Hash)>>,
    /// Tells the header task to start its round again.
    restart_headers: watch::Sender<()>,
    /// Stays `false`, because the engine doesn't sync to the tip yet. The status needs its sender.
    _close_to_tip: watch::Sender<bool>,
    diagnostics: watch::Sender<SyncDiagnostics>,
}

impl<N, V, S, T> Engine<N, V, S, T>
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
    /// Downloads and commits the genesis block by its hash, if the state doesn't have it.
    async fn commit_genesis(&mut self) -> Result<(), Report> {
        let hash = self.network.genesis_hash();

        while !is_held(self.state.clone(), hash)
            .await
            .map_err(|error| eyre!(error))?
        {
            info!("downloading the genesis block");

            let unit = Unit {
                first: Height(0),
                hashes: [hash].into(),
            };
            let fetched = fetch(self.net.clone(), unit, Vec::new()).await;
            if let Some(sender) = fetched.bad {
                self.net.blame(sender);
            }
            if let Some(bound) = fetched.bound.into_iter().next() {
                let answer = commit(self.verifier.clone(), bound.block).await;
                if answer == Some(Answer::Committed) {
                    break;
                }
            }
            sleep(RETRY).await;
        }

        Ok(())
    }

    /// Downloads and commits the blocks above the genesis block.
    async fn sync_blocks(&mut self) -> Result<(), Report> {
        checkpoint::run(self).await;

        warn!(
            last_checkpoint = ?self.max_checkpoint_height,
            "the headers-first sync engine doesn't sync past the last checkpoint yet. \
             Set sync.engine to \"chain_sync\" to sync to the tip"
        );
        std::future::pending().await
    }

    /// Runs a pipeline with `rules` along the lines that `read_line` returns, until the best chain
    /// tip is at `end`.
    async fn run<L>(&mut self, rules: Rules, read_line: impl Fn() -> L, end: Height)
    where
        L: Future<Output = Line> + Send + 'static,
    {
        let mut pipeline = Pipeline::new(rules, now());
        let mut sizes = CallSizes::default();
        // The calls are apart from the other work, because a restart of the round drops them.
        let mut calls = JoinSet::new();
        let mut work: JoinSet<Option<Event>> = JoinSet::new();
        // At most one read of the line runs at a time. Another one can be due after it.
        let mut is_reading = false;
        let mut read_again = true;

        loop {
            if self.chain_tip.best_tip_height() >= Some(end) {
                return;
            }

            for step in pipeline.steps(now()) {
                match step {
                    Step::Fetch { unit, avoid } => {
                        calls.spawn(fetch(self.net.clone(), unit, avoid));
                    }
                    Step::HandDown { attempt, block } => {
                        let answer = commit(self.verifier.clone(), block);
                        work.spawn(async move {
                            let answer = answer.await?;
                            Some(Event::Answered { attempt, answer })
                        });
                    }
                    Step::AskState { height, hash } => {
                        let held = is_held(self.state.clone(), hash);
                        work.spawn(async move {
                            // The block is handed down again if the state doesn't answer, which is
                            // safe.
                            let held = held.await.unwrap_or(false);
                            Some(Event::StateAnswered { height, hash, held })
                        });
                    }
                    Step::Blame { from } => self.net.blame(from),
                    Step::ReadLine => read_again = true,
                    Step::RestartRound => {
                        warn!(
                            tip = ?self.chain_tip.best_tip_height(),
                            "no sync progress for {} minutes, starting the sync round again",
                            NO_PROGRESS.as_secs() / 60,
                        );
                        self.record_restart();
                        calls = JoinSet::new();
                        self.restart_headers.send_replace(());
                        read_again = true;
                    }
                    Step::TellOperator { waiting_for, since } => error!(
                        ?waiting_for,
                        tip = ?self.chain_tip.best_tip_height(),
                        header_tip = ?self.header_tip.borrow().map(|(height, _hash)| height),
                        "no block was committed for {} minutes. If this goes on, restart Zebra, \
                         or set sync.engine to \"chain_sync\"",
                        since.as_secs() / 60,
                    ),
                    // The rules up to the last checkpoint never ask for these.
                    Step::Check { .. } | Step::RejectHeader { .. } => {}
                }
            }
            if read_again && !is_reading {
                let line = read_line();
                work.spawn(async move { Some(Event::Line(line.await)) });
                is_reading = true;
                read_again = false;
            }
            self.diagnostics.send_if_modified(|diagnostics| {
                let in_flight = calls.len() + work.len();
                std::mem::replace(&mut diagnostics.in_flight, in_flight) != in_flight
            });

            let deadline = pipeline.next_deadline().map(Instant::from_std);
            tokio::select! {
                Some(fetched) = calls.join_next() => {
                    // A call that a restart of the round dropped has no result.
                    if let Ok(fetched) = fetched.panic_if_task_has_panicked() {
                        let Fetched { unit, bound, wrong_height, bad, from } = fetched;
                        sizes.add(unit.hashes.len(), bound.iter().map(|body| body.wire_bytes));
                        let call_size = self.net.call_size(sizes.mean());
                        pipeline.set_call_size(call_size.min(sizes.call_limit()));
                        pipeline.fetched(unit, bound, bad, from, now());
                        for (height, hash) in wrong_height {
                            pipeline.wrong_height(height, hash, now());
                        }
                    }
                }

                Some(event) = work.join_next() => match event.panic_if_task_has_panicked().ok().flatten() {
                    Some(Event::Line(Line { first, hashes, lowest_range_end })) => {
                        pipeline.line(first, hashes, lowest_range_end, now());
                        is_reading = false;
                    }
                    Some(Event::Answered { attempt, answer }) => {
                        pipeline.answered(attempt, answer, now());
                    }
                    Some(Event::StateAnswered { height, hash, held }) => {
                        pipeline.state_answered(height, hash, held, now());
                    }
                    None => {}
                },

                Ok(()) = self.chain_tip.best_tip_changed() => {
                    if let Some((height, hash)) = self.chain_tip.best_tip_height_and_hash() {
                        let blocks = pipeline.line_up_to(height, hash);
                        pipeline.best_chain(height, &blocks, now());
                        self.record_progress();
                    }
                }

                Ok(()) = self.header_tip.changed() => {
                    read_again |= pipeline.line_len() < SHORT_LINE || !pipeline.has_lowest_range();
                }

                () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {}
            }
        }
    }

    /// Counts a round that started again because nothing progressed.
    fn record_restart(&self) {
        let reason = RestartReason::SyncStepTimeout;
        metrics::counter!(
            "sync.restart.count",
            "reason" => reason.as_str(),
            "made_progress" => "false",
        )
        .increment(1);

        self.diagnostics.send_modify(|diagnostics| {
            diagnostics.last_restart = Some(reason);
            diagnostics.restarts_without_progress =
                diagnostics.restarts_without_progress.saturating_add(1);
        });
    }

    /// Records that the state committed a block.
    fn record_progress(&self) {
        self.diagnostics.send_if_modified(|diagnostics| {
            std::mem::take(&mut diagnostics.restarts_without_progress) != 0
        });
    }
}

/// The time for the pipeline, which follows tokio's clock.
fn now() -> std::time::Instant {
    Instant::now().into_std()
}

/// Hands `block` to `verifier`, and returns its answer, or `None` if it doesn't answer.
///
/// This also waits until the verifier has room for the block, so the engine's loop doesn't.
async fn commit<V>(verifier: V, block: Arc<Block>) -> Option<Answer>
where
    V: Service<zebra_consensus::Request, Response = block::Hash, Error = BoxError>,
{
    let height = block.coinbase_height();
    let result = timeout(
        ANSWER_TIMEOUT,
        verifier.oneshot(zebra_consensus::Request::Commit(block)),
    )
    .await
    .ok()?;
    let answer = classify(&result);

    match (&result, answer) {
        (Ok(hash), _) => {
            trace!(?height, ?hash, "committed a block");
            metrics::counter!("sync.verified.block.count").increment(1);
        }
        (Err(error), Answer::Duplicate) => debug!(?height, ?error, "the block is a duplicate"),
        (Err(error), _) => info!(?height, ?error, ?answer, "could not commit a block"),
    }
    Some(answer)
}

/// Returns whether one of the state's chains has the block with `hash`.
///
/// A block that is only queued, or on its way to the disk, can still fail, so the state doesn't
/// have it yet.
pub async fn is_held<S>(mut state: S, hash: block::Hash) -> Result<bool, BoxError>
where
    S: Service<zs::Request, Response = zs::Response, Error = BoxError>,
{
    let mut call = async |request| {
        timeout(STATE_TIMEOUT, async {
            state.ready().await?.call(request).await
        })
        .await?
    };

    let location = match call(zs::Request::KnownBlock(hash)).await? {
        zs::Response::KnownBlock(location) => location,
        response => unreachable!("unexpected response to KnownBlock: {response:?}"),
    };
    match location {
        None => Ok(false),
        Some(zs::KnownBlock::Finalized | zs::KnownBlock::BestChain | zs::KnownBlock::SideChain) => {
            Ok(true)
        }
        // The state remembers the blocks that it sent to the disk, so this can also be the answer
        // for a block that was committed since.
        Some(zs::KnownBlock::WriteChannel | zs::KnownBlock::Queue) => {
            match call(zs::Request::AnyChainBlock(hash.into())).await? {
                zs::Response::Block(block) => Ok(block.is_some()),
                response => unreachable!("unexpected response to AnyChainBlock: {response:?}"),
            }
        }
    }
}

/// Returns up to `limit` hashes of the header chain, above the highest block of the state's best
/// chain that is on it, and the height of the first one.
async fn header_line<S>(mut state: S, limit: u32) -> Result<(Height, Vec<block::Hash>), BoxError>
where
    S: Service<zs::Request, Response = zs::Response, Error = BoxError>,
{
    timeout(STATE_TIMEOUT, async {
        let known_blocks = match state.ready().await?.call(zs::Request::BlockLocator).await? {
            zs::Response::BlockLocator(locator) => locator,
            response => unreachable!("unexpected response to BlockLocator: {response:?}"),
        };
        let request = zs::Request::HeaderChainHashes {
            known_blocks,
            limit,
        };
        match state.ready().await?.call(request).await? {
            zs::Response::HeaderChainHashes(Some(hashes)) => Ok(hashes),
            zs::Response::HeaderChainHashes(None) => {
                Err("no block of the best chain is on the header chain".into())
            }
            response => unreachable!("unexpected response to HeaderChainHashes: {response:?}"),
        }
    })
    .await?
}

/// Calls `read` until it succeeds.
fn read_until_ok<F>(read: impl Fn() -> F + Send + 'static) -> BoxFuture<'static, Line>
where
    F: Future<Output = Result<Line, BoxError>> + Send,
{
    Box::pin(async move {
        loop {
            match read().await {
                Ok(line) => return line,
                Err(error) => {
                    debug!(?error, "could not read the header chain, trying again");
                    sleep(LINE_RETRY_DELAY).await;
                }
            }
        }
    })
}
