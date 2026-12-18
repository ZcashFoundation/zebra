//! The syncer downloads and verifies large numbers of blocks from peers to Zebra.
//!
//! It is used when Zebra is a long way behind the current chain tip.

use std::{
    cmp::max,
    collections::{HashMap, HashSet, VecDeque},
    pin::Pin,
    task::Poll,
    time::Duration,
};

use color_eyre::eyre::{eyre, Report};
use futures::{
    future::{self, FutureExt as _},
    stream::{self, FuturesUnordered, StreamExt as _, TryStreamExt as _},
};
use indexmap::IndexSet;
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{mpsc, watch},
    task::JoinError,
    time::{sleep, sleep_until, timeout, Instant},
};
use tower::{
    builder::ServiceBuilder, limit::ConcurrencyLimit, retry::Retry, timeout::Timeout, Service,
    ServiceExt,
};

use zebra_chain::{
    block::{self, Height, HeightDiff},
    chain_tip::ChainTip,
};
use zebra_consensus::{
    error::TransactionError, BlockError, RouterError, VerifyBlockError, VerifyCheckpointError,
};
use zebra_network as zn;
use zebra_state as zs;

use crate::{
    components::sync::downloads::BlockDownloadVerifyError, config::ZebradConfig, BoxError,
};

mod diagnostics;
mod downloads;
pub mod end_of_support;
mod gossip;
mod hedge;
pub(crate) mod progress;
mod recent_sync_lengths;
mod status;

#[cfg(test)]
mod tests;

use downloads::Downloads;
use hedge::SuccessHedge;

pub(crate) use diagnostics::{RestartReason, SyncDiagnostics};
pub use downloads::VERIFICATION_PIPELINE_SCALING_MULTIPLIER;
pub use gossip::{gossip_best_tip_block_hashes, BlockGossipError};
pub use progress::{record_tip_block_delay, show_block_chain_progress};
pub use recent_sync_lengths::RecentSyncLengths;
pub use status::SyncStatus;

/// Match the missing-block errors used by both hedging and sync recovery.
fn is_not_found(error: &dyn std::error::Error) -> bool {
    // TODO: improve this by checking the type (#2908).
    format!("{error:?}").contains("NotFound")
}

/// Orders tip response hashes round-robin across responses, so each peer's next hash is admitted
/// before any peer's later hashes when the lookahead limit caps the batch.
///
/// Duplicates are removed after interleaving, so one response can't bury another peer's next hash
/// deep in its own list.
fn interleave_peer_hashes(
    download_set: &mut IndexSet<block::Hash>,
    mut responses: VecDeque<impl Iterator<Item = block::Hash>>,
) {
    download_set.clear();
    while let Some(mut hashes) = responses.pop_front() {
        if let Some(hash) = hashes.next() {
            download_set.insert(hash);
            responses.push_back(hashes);
        }
    }
}

/// Controls the number of peers used for each ObtainTips and ExtendTips request.
const FANOUT: usize = 3;

/// Limits concurrent discovery membership checks against the shared state service.
const KNOWN_BLOCK_CHECK_CONCURRENCY: usize = 16;

/// Controls how many times we will retry each block download.
///
/// Failing block downloads is important because it defends against peers who
/// feed us bad hashes. But spurious failures of valid blocks cause the syncer to
/// restart from the previous checkpoint, potentially re-downloading blocks.
///
/// We also hedge requests, so we may retry up to twice this many times. Hedged
/// retries may be concurrent, inner retries are sequential.
const BLOCK_DOWNLOAD_RETRY_LIMIT: usize = 3;

/// Controls how many times the syncer will re-request a block whose download
/// failed because no peer delivered it (a `NotFound`), before giving up and
/// letting the normal tip re-walk handle it.
///
/// Without this re-request, a single missing block at the checkpoint frontier
/// is dropped and never re-fetched, wedging the whole verify pipeline until the
/// 8-minute `BLOCK_VERIFY_TIMEOUT` fires (#5709). Each attempt already goes
/// through the tower-level `BLOCK_DOWNLOAD_RETRY_LIMIT` (and hedging), so this
/// is a coarse, hash-scoped retry on top of an exhausted per-request retry.
const MAX_BLOCK_REOBTAIN_RETRIES: u8 = 3;

/// The fewest `TransparentInputNotFound` drops without a verified block before the sync
/// restarts, so a low `full_verify_concurrency_limit` can't disable the #11168 exemption.
const MIN_UTXO_RACE_DROPS_BEFORE_RESTART: usize = 4;

/// A lower bound on the user-specified checkpoint verification concurrency limit.
///
/// Set to the maximum checkpoint interval, so the pipeline holds around a checkpoint's
/// worth of blocks.
///
/// ## Security
///
/// If a malicious node is chosen for an ObtainTips or ExtendTips request, it can
/// provide up to 500 malicious block hashes. These block hashes will be
/// distributed across all available peers. Assuming there are around 50 connected
/// peers, the malicious node will receive approximately 10 of those block requests.
///
/// Malicious deserialized blocks can take up a large amount of RAM, see
/// [`super::inbound::downloads::MAX_INBOUND_CONCURRENCY`] and #1880 for details.
/// So we want to keep the lookahead limit reasonably small.
///
/// Invalid blocks are dropped without cancelling unrelated downloads. The lookahead limit bounds
/// retained tasks, and verification timeouts release blocks whose ancestors never arrive.
pub const MIN_CHECKPOINT_CONCURRENCY_LIMIT: usize = zebra_consensus::MAX_CHECKPOINT_HEIGHT_GAP;

/// The default for the user-specified lookahead limit.
///
/// See [`MIN_CHECKPOINT_CONCURRENCY_LIMIT`] for details.
pub const DEFAULT_CHECKPOINT_CONCURRENCY_LIMIT: usize = MAX_TIPS_RESPONSE_HASH_COUNT * 2;

/// A lower bound on the user-specified concurrency limit.
///
/// If the concurrency limit is 0, Zebra can't download or verify any blocks.
pub const MIN_CONCURRENCY_LIMIT: usize = 1;

/// The expected maximum number of hashes in an ObtainTips or ExtendTips response.
///
/// This is used to allow block heights that are slightly beyond the lookahead limit,
/// but still limit the number of blocks in the pipeline between the downloader and
/// the state.
///
/// See [`MIN_CHECKPOINT_CONCURRENCY_LIMIT`] for details.
pub const MAX_TIPS_RESPONSE_HASH_COUNT: usize = 500;

/// Controls how long we wait for a tips response to return.
///
/// ## Correctness
///
/// If this timeout is removed (or set too high), the syncer will sometimes hang.
///
/// If this timeout is set too low, the syncer will sometimes get stuck in a
/// failure loop.
pub const TIPS_RESPONSE_TIMEOUT: Duration = Duration::from_secs(6);

/// How many rounds of [`FANOUT`] requests `extend_tips` sends for a tip before dropping it,
/// when no peer answers a round.
const EXTEND_TIP_ROUNDS: usize = 3;

/// Controls how long we wait between gossiping successive batches of transactions.
///
/// ## Correctness
///
/// If this timeout is set too high, transactions won't propagate through
/// the network efficiently.
///
/// If this timeout is set too low, the peer set and remote peers can get overloaded.
#[cfg(not(test))]
pub const PEER_GOSSIP_DELAY: Duration = Duration::from_secs(7);

/// Keep gossip throttled in unit tests without waiting for real peer-network delays.
#[cfg(test)]
pub const PEER_GOSSIP_DELAY: Duration = Duration::from_millis(10);

/// The per-peer wire-response budget used to derive complete download deadlines.
///
/// Connections start this timeout at dispatch, not while waiting for capacity. The complete sync
/// operation is separately bounded by [`BLOCK_DOWNLOAD_ROUND_TIMEOUT`].
pub(super) const BLOCK_DOWNLOAD_TIMEOUT: Duration = zn::constants::REQUEST_TIMEOUT;

/// Bounds one complete block download round, including readiness, capacity waits and both hedges.
///
/// Reuse the existing four-attempt response budget rather than charging capacity waits as attempts.
/// The retry limit is the constant 3, so conversion to u32 is lossless.
const BLOCK_DOWNLOAD_ROUND_TIMEOUT: Duration =
    BLOCK_DOWNLOAD_TIMEOUT.saturating_mul(BLOCK_DOWNLOAD_RETRY_LIMIT as u32 + 1);

/// Controls how long we wait for a block verify request to complete.
///
/// This timeout makes sure that the syncer doesn't hang when:
///  - the lookahead queue is full, and
///  - all pending verifications:
///    - are waiting on a missing download request,
///    - are waiting on a download or verify request that has failed, but we have
///      deliberately ignored the error,
///    - are for blocks a long way ahead of the current tip, or
///    - are for invalid blocks which will never verify, because they depend on
///      missing blocks or transactions.
///
/// These conditions can happen during normal operation - they are not bugs.
///
/// This timeout also mitigates or hides the following kinds of bugs:
///  - all pending verifications:
///    - are waiting on a download or verify request that has failed, but we have
///      accidentally dropped the error,
///    - are waiting on a download request that has hung inside Zebra,
///    - are on tokio threads that are waiting for blocked operations.
///
/// ## Correctness
///
/// If this timeout is removed (or set too high), the syncer will sometimes hang.
///
/// If this timeout is set too low, the syncer will sometimes get stuck in a
/// failure loop.
///
/// We've observed spurious 15 minute timeouts when a lot of blocks are being committed to
/// the state. But there are also some blocks that seem to hang entirely, and never return.
///
/// So we allow about half the spurious timeout, which might cause some re-downloads.
pub(super) const BLOCK_VERIFY_TIMEOUT: Duration = Duration::from_secs(8 * 60);

/// A shorter timeout used for the first few blocks after the final checkpoint.
///
/// This is a workaround for bug #5125, where the first fully validated blocks
/// after the final checkpoint fail with a timeout, due to a UTXO race condition.
const FINAL_CHECKPOINT_BLOCK_VERIFY_TIMEOUT: Duration = Duration::from_secs(2 * 60);

/// The number of blocks after the final checkpoint that get the shorter timeout.
///
/// We've only seen this error on the first few blocks after the final checkpoint.
const FINAL_CHECKPOINT_BLOCK_VERIFY_TIMEOUT_LIMIT: HeightDiff = 100;

/// Controls how long we wait to restart syncing after finishing a sync run.
///
/// This delay should be long enough to:
///   - allow zcashd peers to process pending requests. If the node only has a
///     few peers, we want to clear as much peer state as possible. In
///     particular, zcashd sends "next block range" hints, based on zcashd's
///     internal model of our sync progress. But we want to discard these hints,
///     so they don't get confused with ObtainTips and ExtendTips responses, and
///   - allow in-progress downloads to time out.
///
/// This delay is particularly important on instances with slow or unreliable
/// networks, and on testnet, which has a small number of slow peers.
///
/// Using a prime number makes sure that syncer fanouts don't synchronise with other crawls.
///
/// ## Correctness
///
/// If this delay is removed (or set too low), the syncer will
/// sometimes get stuck in a failure loop, due to leftover downloads from
/// previous sync runs.
///
/// Networks can override this delay, see
/// [`Network::sync_restart_delay`](zebra_chain::parameters::Network::sync_restart_delay).
const SYNC_RESTART_DELAY: Duration = Duration::from_secs(67);

/// Controls how long we wait to retry a failed attempt to download
/// and verify the genesis block.
///
/// This timeout gives the crawler time to find better peers.
///
/// ## Security
///
/// If this timeout is removed (or set too low), Zebra will immediately retry
/// to download and verify the genesis block from its peers. This can cause
/// a denial of service on those peers.
///
/// If this timeout is too short, old or buggy nodes will keep making useless
/// network requests. If there are a lot of them, it could overwhelm the network.
const GENESIS_TIMEOUT_RETRY: Duration = Duration::from_secs(10);

/// Which syncer downloads the blocks that the node doesn't have.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncEngine {
    /// [`ChainSync`], which follows the block hashes that peers send.
    #[default]
    ChainSync,
    /// [`BlockSync`](crate::components::block_sync::BlockSync), which verifies the block headers
    /// first, and downloads the blocks of verified headers.
    HeadersFirst,
}

impl SyncEngine {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Sync configuration section.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// The syncer that downloads the blocks that the node doesn't have, when it is behind.
    ///
    /// - `chain_sync`: follows the lists of block hashes that peers send. This is the default.
    /// - `headers_first`: verifies the block headers first, then downloads the blocks of verified
    ///   headers. This is incomplete: it doesn't sync past the last checkpoint yet.
    ///
    /// Zebra reads this when it starts. Both syncers use the same state, so it can be changed
    /// between two runs.
    ///
    /// `zebrad generate` leaves out the default, because the other engine is only for testing.
    #[serde(skip_serializing_if = "SyncEngine::is_default")]
    pub engine: SyncEngine,

    /// The number of parallel block download requests.
    ///
    /// This is set to a low value by default, to avoid task and
    /// network contention. Increasing this value may improve
    /// performance on machines with a fast network connection.
    #[serde(alias = "max_concurrent_block_requests")]
    pub download_concurrency_limit: usize,

    /// The number of blocks submitted in parallel to the checkpoint verifier.
    ///
    /// Increasing this limit increases the buffer size, so it reduces
    /// the impact of an individual block request failing. However, it
    /// also increases memory and CPU usage if block validation stalls,
    /// or there are some large blocks in the pipeline.
    ///
    /// The block size limit is 2MB, so in theory, this could represent multiple
    /// gigabytes of data, if we downloaded arbitrary blocks. However,
    /// because we randomly load balance outbound requests, and separate
    /// block download from obtaining block hashes, an adversary would
    /// have to control a significant fraction of our peers to lead us
    /// astray.
    ///
    /// For reliable checkpoint syncing, Zebra enforces a
    /// [`MIN_CHECKPOINT_CONCURRENCY_LIMIT`].
    ///
    /// This is set to a high value by default, to avoid verification pipeline stalls.
    /// Decreasing this value reduces RAM usage.
    ///
    /// The `headers_first` engine has a fixed limit instead.
    #[serde(alias = "lookahead_limit")]
    pub checkpoint_verify_concurrency_limit: usize,

    /// The number of blocks submitted in parallel to the full verifier.
    ///
    /// This is set to a low value by default, to avoid verification timeouts on large blocks.
    /// Increasing this value may improve performance on machines with many cores.
    pub full_verify_concurrency_limit: usize,

    /// The number of threads used to verify signatures, proofs, and other CPU-intensive code.
    ///
    /// If the number of threads is not configured or zero, Zebra uses the number of logical cores.
    /// If the number of logical cores can't be detected, Zebra uses one thread.
    /// For details, see [the `rayon` documentation](https://docs.rs/rayon/latest/rayon/struct.ThreadPoolBuilder.html#method.num_threads).
    pub parallel_cpu_threads: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            engine: SyncEngine::default(),

            // 2/3 of the default outbound peer limit.
            download_concurrency_limit: 50,

            // A few max-length checkpoints.
            checkpoint_verify_concurrency_limit: DEFAULT_CHECKPOINT_CONCURRENCY_LIMIT,

            // This default is deliberately very low, so Zebra can verify a few large blocks in under 60 seconds,
            // even on machines with only a few cores.
            //
            // This lets users see the committed block height changing in every progress log,
            // and avoids hangs due to out-of-order verifications flooding the CPUs.
            //
            // TODO:
            // - limit full verification concurrency based on block transaction counts?
            // - move more disk work to blocking tokio threads,
            //   and CPU work to the rayon thread pool inside blocking tokio threads
            full_verify_concurrency_limit: 20,

            // Use one thread per CPU.
            //
            // If this causes tokio executor starvation, move CPU-intensive tasks to rayon threads,
            // or reserve a few cores for tokio threads, based on `num_cpus()`.
            parallel_cpu_threads: 0,
        }
    }
}

/// Helps work around defects in the bitcoin protocol by checking whether
/// the returned hashes actually extend a chain tip.
#[derive(Copy, Clone, Debug, Hash, PartialEq, Eq)]
struct CheckedTip {
    tip: block::Hash,
    expected_next: block::Hash,
}

pub struct ChainSync<ZN, ZS, ZSR, ZV, ZSTip>
where
    ZN: Service<zn::Request, Response = zn::Response, Error = BoxError>
        + Send
        + Sync
        + Clone
        + 'static,
    ZN::Future: Send + 'static,
    ZS: Service<zs::Request, Response = zs::Response, Error = BoxError>
        + Send
        + Sync
        + Clone
        + 'static,
    ZS::Future: Send,
    ZSR: Service<zs::ReadRequest, Response = zs::ReadResponse, Error = BoxError>
        + Send
        + Sync
        + Clone
        + 'static,
    ZSR::Future: Send,
    ZV: Service<zebra_consensus::Request, Response = block::Hash, Error = BoxError>
        + Send
        + Sync
        + Clone
        + 'static,
    ZV::Future: Send,
    ZSTip: ChainTip + Clone + Send + 'static,
{
    // Configuration
    //
    /// The genesis hash for the configured network
    genesis_hash: block::Hash,

    /// The largest block height for the checkpoint verifier, based on the current config.
    max_checkpoint_height: Height,

    /// The configured checkpoint verification concurrency limit, after applying the minimum limit.
    checkpoint_verify_concurrency_limit: usize,

    /// The configured full verification concurrency limit, after applying the minimum limit.
    full_verify_concurrency_limit: usize,

    /// Optional network override for the delay between sync restarts.
    restart_delay: Option<Duration>,

    // Services
    //
    /// A network service which is used to perform ObtainTips and ExtendTips
    /// requests.
    ///
    /// Has no retry logic, because failover is handled using fanout.
    tip_network: Timeout<ZN>,

    /// A service which downloads and verifies blocks, using the provided
    /// network and verifier services.
    downloads: Pin<
        Box<
            Downloads<
                ConcurrencyLimit<SuccessHedge<ConcurrencyLimit<Retry<zn::RetryLimit, ZN>>>>,
                Timeout<ZV>,
                ZSR,
                ZSTip,
            >,
        >,
    >,

    /// The cached block chain state.
    state: ZS,

    /// Allows efficient access to the best tip of the blockchain.
    latest_chain_tip: ZSTip,

    // Internal sync state
    //
    /// The tips that the syncer is currently following.
    prospective_tips: HashSet<CheckedTip>,

    /// The lengths of recent sync responses.
    recent_syncs: RecentSyncLengths,

    /// Receiver that is `true` when the downloader is past the lookahead limit.
    /// This is based on the downloaded block height and the state tip height.
    past_lookahead_limit_receiver: zs::WatchReceiver<bool>,

    /// Sender for reporting peer addresses that advertised unexpectedly invalid transactions.
    misbehavior_sender: mpsc::Sender<zn::MisbehaviorReport>,

    /// Blocks whose download failed with `NotFound` and should be re-requested on
    /// the next sync round, instead of being silently dropped (#5709).
    reobtain_hashes: IndexSet<block::Hash>,

    /// Per-hash count of how many times a `NotFound` block has been re-requested,
    /// bounded by [`MAX_BLOCK_REOBTAIN_RETRIES`].
    block_reobtain_retries: HashMap<block::Hash, u8>,

    /// `TransparentInputNotFound` drops since the last verified block, bounded by the
    /// full-verify concurrency limit so a poisoned hash batch can't suppress restarts.
    utxo_race_drops: usize,

    /// Publishes the syncer state that the progress task logs when sync stalls.
    diagnostics: watch::Sender<SyncDiagnostics>,
}

/// A sync round that ended early, and why.
#[derive(Debug)]
struct RestartError {
    reason: RestartReason,
    /// The block error kind, for [`RestartReason::BlockError`].
    kind: Option<&'static str>,
    error: Report,
}

impl RestartError {
    fn new(reason: RestartReason, error: impl Into<Report>) -> Self {
        Self {
            reason,
            kind: None,
            error: error.into(),
        }
    }
}

/// Polls the network to determine whether further blocks are available and
/// downloads them.
///
/// This component is used for initial block sync, but the `Inbound` service is
/// responsible for participating in the gossip protocols used for block
/// diffusion.
impl<ZN, ZS, ZSR, ZV, ZSTip> ChainSync<ZN, ZS, ZSR, ZV, ZSTip>
where
    ZN: Service<zn::Request, Response = zn::Response, Error = BoxError>
        + Send
        + Sync
        + Clone
        + 'static,
    ZN::Future: Send + 'static,
    ZS: Service<zs::Request, Response = zs::Response, Error = BoxError>
        + Send
        + Sync
        + Clone
        + 'static,
    ZS::Future: Send,
    ZSR: Service<zs::ReadRequest, Response = zs::ReadResponse, Error = BoxError>
        + Send
        + Sync
        + Clone
        + 'static,
    ZSR::Future: Send,
    ZV: Service<zebra_consensus::Request, Response = block::Hash, Error = BoxError>
        + Send
        + Sync
        + Clone
        + 'static,
    ZV::Future: Send,
    ZSTip: ChainTip + Clone + Send + 'static,
{
    /// Returns a new syncer instance, using:
    ///  - chain: the zebra-chain `Network` to download (Mainnet or Testnet)
    ///  - peers: the zebra-network peers to contact for downloads
    ///  - verifier: the zebra-consensus verifier that checks the chain
    ///  - state: the zebra-state that stores the chain
    ///  - read_state: a read-only handle to the zebra-state, used to check downloaded block heights
    ///  - latest_chain_tip: the latest chain tip from `state`
    ///
    /// Also returns a [`SyncStatus`] to check if the syncer has likely reached the chain tip.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: &ZebradConfig,
        max_checkpoint_height: Height,
        peers: ZN,
        verifier: ZV,
        state: ZS,
        read_state: ZSR,
        latest_chain_tip: ZSTip,
        misbehavior_sender: mpsc::Sender<zn::MisbehaviorReport>,
    ) -> (Self, SyncStatus) {
        let mut download_concurrency_limit = config.sync.download_concurrency_limit;
        let mut checkpoint_verify_concurrency_limit =
            config.sync.checkpoint_verify_concurrency_limit;
        let mut full_verify_concurrency_limit = config.sync.full_verify_concurrency_limit;

        if download_concurrency_limit < MIN_CONCURRENCY_LIMIT {
            warn!(
                "configured download concurrency limit {} too low, increasing to {}",
                config.sync.download_concurrency_limit, MIN_CONCURRENCY_LIMIT,
            );

            download_concurrency_limit = MIN_CONCURRENCY_LIMIT;
        }

        if checkpoint_verify_concurrency_limit < MIN_CHECKPOINT_CONCURRENCY_LIMIT {
            warn!(
                "configured checkpoint verify concurrency limit {} too low, increasing to {}",
                config.sync.checkpoint_verify_concurrency_limit, MIN_CHECKPOINT_CONCURRENCY_LIMIT,
            );

            checkpoint_verify_concurrency_limit = MIN_CHECKPOINT_CONCURRENCY_LIMIT;
        }

        if full_verify_concurrency_limit < MIN_CONCURRENCY_LIMIT {
            warn!(
                "configured full verify concurrency limit {} too low, increasing to {}",
                config.sync.full_verify_concurrency_limit, MIN_CONCURRENCY_LIMIT,
            );

            full_verify_concurrency_limit = MIN_CONCURRENCY_LIMIT;
        }

        let tip_network = Timeout::new(peers.clone(), TIPS_RESPONSE_TIMEOUT);

        // Capacity waiting stays inside the network request and does not consume a retry.
        // Connections start response deadlines at wire dispatch; Downloads bounds readiness
        // and the complete hedged retry operation with one absolute deadline.
        // Hedge entire retry sequences so individual peer failures are retried before hedging.
        // The inner limit bounds active sequences across both arms; exhausted arms release it
        // immediately so their delayed siblings can start even at a limit of one.
        // The outer limit bounds logical downloads, holding admission while any arm can succeed.
        // Success, final failure, or cancellation releases it before block verification starts.
        let block_network = SuccessHedge::new(
            ServiceBuilder::new()
                .concurrency_limit(download_concurrency_limit)
                .retry(zn::RetryLimit::new(BLOCK_DOWNLOAD_RETRY_LIMIT))
                .service(peers),
        );
        let block_network = ConcurrencyLimit::new(block_network, download_concurrency_limit);

        // We apply a timeout to the verifier to avoid hangs due to missing earlier blocks.
        let verifier = Timeout::new(verifier, BLOCK_VERIFY_TIMEOUT);

        let (sync_status, recent_syncs) = SyncStatus::new_for_network(&config.network.network);
        let (past_lookahead_limit_sender, past_lookahead_limit_receiver) = watch::channel(false);
        let past_lookahead_limit_receiver = zs::WatchReceiver::new(past_lookahead_limit_receiver);

        let downloads = Box::pin(Downloads::new(
            block_network,
            verifier,
            read_state,
            latest_chain_tip.clone(),
            past_lookahead_limit_sender,
            max(
                checkpoint_verify_concurrency_limit,
                full_verify_concurrency_limit,
            ),
            max_checkpoint_height,
        ));

        let (diagnostics, diagnostics_receiver) = watch::channel(SyncDiagnostics {
            in_flight_blocks: downloads.in_flight_blocks(),
            ..SyncDiagnostics::default()
        });
        let sync_status = sync_status.with_diagnostics(diagnostics_receiver);

        let new_syncer = Self {
            genesis_hash: config.network.network.genesis_hash(),
            max_checkpoint_height,
            checkpoint_verify_concurrency_limit,
            full_verify_concurrency_limit,
            restart_delay: config.network.network.sync_restart_delay(),
            tip_network,
            downloads,
            state,
            latest_chain_tip,
            prospective_tips: HashSet::new(),
            recent_syncs,
            past_lookahead_limit_receiver,
            misbehavior_sender,
            reobtain_hashes: IndexSet::new(),
            block_reobtain_retries: HashMap::new(),
            utxo_race_drops: 0,
            diagnostics,
        };

        (new_syncer, sync_status)
    }

    /// Runs the syncer to synchronize the chain and keep it synchronized.
    #[instrument(skip(self))]
    pub async fn sync(mut self) -> Result<(), Report> {
        // We can't download the genesis block using our normal algorithm,
        // due to protocol limitations
        self.request_genesis().await?;

        loop {
            let start_tip = self.latest_chain_tip.best_tip_height();
            let result = self.try_to_sync().await;
            if result.is_err() {
                self.count_finished_block_errors();
                self.downloads.cancel_all();
                self.reobtain_hashes.clear();
                self.block_reobtain_retries.clear();
            }

            self.update_metrics();

            let restart_delay = self.restart_delay.unwrap_or(SYNC_RESTART_DELAY);
            let state_tip = self.latest_chain_tip.best_tip_height();
            let made_progress = state_tip > start_tip;
            let (reason, kind, error) = match result {
                Ok(reason) => (reason, None, None),
                Err(restart) => (
                    restart.reason,
                    restart.kind,
                    Some(format!("{:#}", restart.error)),
                ),
            };
            self.record_restart(reason, made_progress);

            if error.is_some() && !made_progress {
                warn!(
                    reason = reason.as_str(),
                    kind,
                    error,
                    timeout = ?restart_delay,
                    ?state_tip,
                    "sync failed without advancing the state tip, waiting to restart sync"
                );
            } else {
                info!(
                    reason = reason.as_str(),
                    kind,
                    made_progress,
                    error,
                    timeout = ?restart_delay,
                    ?state_tip,
                    "waiting to restart sync"
                );
            }
            sleep(restart_delay).await;
        }
    }

    /// Counts a finished sync round.
    fn record_restart(&self, reason: RestartReason, made_progress: bool) {
        metrics::counter!(
            "sync.restart.count",
            "reason" => reason.as_str(),
            "made_progress" => if made_progress { "true" } else { "false" },
        )
        .increment(1);

        self.diagnostics.send_modify(|diagnostics| {
            diagnostics.last_restart = Some(reason);
            diagnostics.restarts_without_progress = if made_progress {
                0
            } else {
                diagnostics.restarts_without_progress.saturating_add(1)
            };
        });
    }

    /// Tries to synchronize the chain as far as it can.
    ///
    /// Obtains some prospective tips and iteratively tries to extend them and download the missing
    /// blocks.
    ///
    /// Returns `Ok` if it was able to synchronize as much of the chain as it could, and then ran
    /// out of prospective tips or made no chain progress within [`BLOCK_VERIFY_TIMEOUT`].
    /// Either way, Zebra should attempt to obtain some more tips after the restart delay,
    /// without cancelling unrelated downloads.
    ///
    /// Returns `Err` if an unrecoverable service error or a timeout obtaining initial tips
    /// requires resetting the synchronization.
    #[instrument(skip(self))]
    async fn try_to_sync(&mut self) -> Result<RestartReason, RestartError> {
        self.prospective_tips = HashSet::new();
        self.utxo_race_drops = 0;
        self.downloads.take_cancelled_network_wait();

        // Reap the previous round even if the new tips never enter `try_to_sync_once`.
        // Unfinished downloads can still make progress while we obtain fresh tips.
        while let Poll::Ready(Some(response)) = futures::poll!(self.downloads.next()) {
            self.handle_block_response(response)
                .map_err(Self::block_restart_error)?;
        }
        // Preserve retry budgets for retained downloads, but discard terminal failures.
        self.block_reobtain_retries.retain(|hash, _| {
            self.downloads.is_queued(hash) || self.reobtain_hashes.contains(hash)
        });

        info!(
            state_tip = ?self.latest_chain_tip.best_tip_height(),
            "starting sync, obtaining new tips"
        );
        // Queueing the blocks it finds can wait for network capacity for longer than this timeout.
        let mut extra_hashes = match timeout(SYNC_RESTART_DELAY, self.obtain_tips()).await {
            Ok(tips) => {
                tips.map_err(|e| Self::tips_restart_error(RestartReason::ObtainTipsError, e))?
            }
            Err(elapsed) => {
                return Err(self.stage_timeout_error(RestartReason::ObtainTipsTimeout, elapsed));
            }
        };
        self.update_metrics();

        let mut chain_tip = self.latest_chain_tip.clone();
        let mut last_height = chain_tip.best_tip_height();
        let mut progress_deadline = Instant::now() + BLOCK_VERIFY_TIMEOUT;
        while !self.prospective_tips.is_empty()
            || !extra_hashes.is_empty()
            || !self.reobtain_hashes.is_empty()
        {
            let result = {
                let step = self.try_to_sync_once(extra_hashes);
                tokio::pin!(step);
                loop {
                    tokio::select! {
                        biased;
                        Ok(()) = chain_tip.best_tip_changed() => {
                            let height = chain_tip.best_tip_height();
                            if height > last_height {
                                last_height = height;
                                progress_deadline = Instant::now() + BLOCK_VERIFY_TIMEOUT;
                            }
                        }
                        result = &mut step => break Some(result),
                        _ = sleep_until(progress_deadline) => break None,
                    }
                }
            };
            match result {
                Some(result) => extra_hashes = result?,
                None => {
                    self.count_cancelled_network_wait();
                    info!("no chain progress before the sync deadline, backing off");
                    return Ok(RestartReason::SyncStepTimeout);
                }
            }
        }

        info!("exhausted prospective tip set");

        Ok(RestartReason::ExhaustedTips)
    }

    /// Tries to synchronize the chain once, using the existing `extra_hashes`.
    ///
    /// Tries to extend the existing tips and download the missing blocks.
    ///
    /// Returns `Ok(extra_hashes)` if it was able to extend once and synchronize sone of the chain.
    /// Returns `Err` if there was an unrecoverable error and restarting the synchronization is
    /// necessary.
    #[instrument(skip(self, extra_hashes))]
    async fn try_to_sync_once(
        &mut self,
        mut extra_hashes: IndexSet<block::Hash>,
    ) -> Result<IndexSet<block::Hash>, RestartError> {
        // Check whether any block tasks are currently ready.
        while let Poll::Ready(Some(rsp)) = futures::poll!(self.downloads.next()) {
            // Some temporary errors are ignored, and syncing continues with other blocks.
            // If it turns out they were actually important, syncing will run out of blocks, and
            // the syncer will reset itself.
            self.handle_block_response(rsp)
                .map_err(Self::block_restart_error)?;
        }
        // Re-request any blocks that just failed with `NotFound`, before pausing
        // on the lookahead limit (#5709).
        self.reobtain_missing_blocks().await;
        self.update_metrics();

        // Pause new downloads while the syncer or downloader are past their lookahead limits.
        //
        // To avoid a deadlock or long waits for blocks to expire, we ignore the download
        // lookahead limit when there are only a small number of blocks waiting.
        while !self.downloads.is_empty()
            && (self.downloads.in_flight() >= self.lookahead_limit()
                || (self.downloads.in_flight() >= self.lookahead_limit() / 2
                    && self.past_lookahead_limit_receiver.cloned_watch_data()))
        {
            trace!(
                tips.len = self.prospective_tips.len(),
                in_flight = self.downloads.in_flight(),
                extra_hashes = extra_hashes.len(),
                lookahead_limit = self.lookahead_limit(),
                state_tip = ?self.latest_chain_tip.best_tip_height(),
                "waiting for pending blocks",
            );

            let response = self.downloads.next().await.expect("downloads is nonempty");

            self.handle_block_response(response)
                .map_err(Self::block_restart_error)?;
            // A block that just failed with `NotFound` is what unblocks the
            // verifier, so re-request it now rather than waiting for the pause
            // loop to clear — which it cannot until this block arrives (#5709).
            self.reobtain_missing_blocks().await;
            self.update_metrics();
        }

        // Once we're below the lookahead limit, we can request more blocks or hashes.
        if !extra_hashes.is_empty() {
            debug!(
                tips.len = self.prospective_tips.len(),
                in_flight = self.downloads.in_flight(),
                extra_hashes = extra_hashes.len(),
                lookahead_limit = self.lookahead_limit(),
                state_tip = ?self.latest_chain_tip.best_tip_height(),
                "requesting more blocks",
            );

            let response = self.request_blocks(extra_hashes).await;
            extra_hashes =
                Self::handle_hash_response(response).map_err(Self::block_restart_error)?;
        } else {
            info!(
                tips.len = self.prospective_tips.len(),
                in_flight = self.downloads.in_flight(),
                extra_hashes = extra_hashes.len(),
                lookahead_limit = self.lookahead_limit(),
                state_tip = ?self.latest_chain_tip.best_tip_height(),
                "extending tips",
            );

            extra_hashes = self
                .extend_tips()
                .await
                .map_err(|e| Self::tips_restart_error(RestartReason::ExtendTipsError, e))?;
        }
        self.update_metrics();

        Ok(extra_hashes)
    }

    /// Re-issues downloads for blocks that failed with `NotFound` (#5709).
    ///
    /// These are re-requested even while the download pipeline is past its
    /// lookahead limit, because a missing low block is exactly what stops the
    /// checkpoint verifier from advancing. Waiting for the lookahead pause to
    /// clear would deadlock — the pause cannot clear until this block arrives.
    /// The per-hash retry count is bounded by [`MAX_BLOCK_REOBTAIN_RETRIES`].
    /// Blocks that can't get network capacity before the download deadline stay queued for the
    /// next sync round.
    async fn reobtain_missing_blocks(&mut self) {
        if self.reobtain_hashes.is_empty() {
            return;
        }

        while let Some(hash) = self.reobtain_hashes.first().copied() {
            // Keep the hash queued across the await: the progress deadline can cancel dispatch.
            // A duplicate means the block is already being handled, and a rejected early relay
            // block can't be valid.
            if let Err(error) = self.queue_block(hash).await {
                trace!(?hash, ?error, "re-download of missing block not queued");
                // Any other error means the network failed or wasn't ready before the download
                // deadline. Keep this block and the rest for the next sync round, rather than
                // dropping blocks the verifier is waiting for, or waiting out each deadline.
                if !matches!(
                    error,
                    BlockDownloadVerifyError::DuplicateBlockQueuedForDownload { .. }
                        | BlockDownloadVerifyError::AlreadyRejected { .. }
                ) {
                    break;
                }
            }
            self.reobtain_hashes.shift_remove(&hash);
        }
    }

    /// Given a block_locator list fan out request for subsequent hashes to
    /// multiple peers
    #[instrument(skip(self))]
    async fn obtain_tips(&mut self) -> Result<IndexSet<block::Hash>, Report> {
        let stage_start = std::time::Instant::now();

        let block_locator = self
            .state
            .ready()
            .await
            .map_err(|e| eyre!(e))?
            .call(zebra_state::Request::BlockLocator)
            .await
            .map(|response| match response {
                zebra_state::Response::BlockLocator(block_locator) => block_locator,
                _ => unreachable!(
                    "GetBlockLocator request can only result in Response::BlockLocator"
                ),
            })
            .map_err(|e| eyre!(e))?;

        debug!(
            tip = ?block_locator.first().expect("we have at least one block locator object"),
            ?block_locator,
            "got block locator and trying to obtain new chain tips"
        );

        let mut requests = FuturesUnordered::new();
        for attempt in 0..FANOUT {
            if attempt > 0 {
                // Let other tasks run, so we're more likely to choose a different peer.
                //
                // TODO: move fanouts into the PeerSet, so we always choose different peers (#2214)
                tokio::task::yield_now().await;
            }

            let ready_tip_network = self.tip_network.ready().await;
            requests.push(tokio::spawn(ready_tip_network.map_err(|e| eyre!(e))?.call(
                zn::Request::FindBlocks {
                    known_blocks: block_locator.clone(),
                    stop: None,
                },
            )));
        }

        let mut download_set = IndexSet::new();
        let mut response_candidates = Vec::with_capacity(FANOUT);
        let mut peer_hashes = VecDeque::new();
        while let Some(res) = requests.next().await {
            match res.unwrap_or_else(|e @ JoinError { .. }| {
                if e.is_panic() {
                    panic!("panic in obtain tips task: {e:?}");
                } else {
                    info!(
                        "task error during obtain tips task: {e:?},\
                     is Zebra shutting down?"
                    );
                    Err(e.into())
                }
            }) {
                Ok(zn::Response::BlockHashes(hashes)) => {
                    trace!(?hashes);

                    if hashes.is_empty() {
                        continue;
                    }

                    let mut first_unknown = None;
                    for (i, &hash) in hashes.iter().enumerate() {
                        if !self.state_contains(hash).await? {
                            first_unknown = Some(i);
                            break;
                        }
                    }

                    debug!(hashes.len = ?hashes.len(), ?first_unknown);

                    let unknown_hashes = if let Some(index) = first_unknown {
                        &hashes[index..]
                    } else {
                        continue;
                    };

                    trace!(?unknown_hashes);

                    if let Some(end) = unknown_hashes.rchunks_exact(2).next() {
                        let new_tip = CheckedTip {
                            tip: end[0],
                            expected_next: end[1],
                        };

                        // Preserve original candidates until state filtering decides eligibility.
                        response_candidates.push((new_tip, unknown_hashes.to_vec()));
                    } else {
                        debug!("downloading response that extends only one block");
                    }

                    let prev_download_len = download_set.len();
                    download_set.extend(unknown_hashes);
                    let new_download_len = download_set.len();
                    let new_hashes = new_download_len - prev_download_len;
                    debug!(new_hashes, "added hashes to download set");
                    metrics::histogram!("sync.obtain.response.hash.count")
                        .record(new_hashes as f64);
                    let known_hashes = hashes.len() - unknown_hashes.len();
                    peer_hashes.push_back(hashes.into_iter().skip(known_hashes));
                }
                Ok(_) => unreachable!("network returned wrong response"),
                // We ignore this error because we made multiple fanout requests.
                // Peers send nothing when they have no new hashes, so timeouts are expected at the tip.
                Err(error) => debug!(%error, "tip request failed"),
            }
        }

        // Interleave before filtering so rebuilding the set cannot restore committed hashes.
        interleave_peer_hashes(&mut download_set, peer_hashes);

        // Filter after deduplication without discarding other peers' useful work.
        let state = self.state.clone();
        let download_set = stream::iter(download_set)
            .map(move |hash| {
                let state = state.clone();

                async move {
                    let response = state
                        .oneshot(zs::Request::KnownBlock(hash))
                        .await
                        .map_err(|error| eyre!(error))?;
                    let zs::Response::KnownBlock(location) = response else {
                        unreachable!("wrong response to known block request");
                    };

                    // As in `state_contains`, queued blocks still need their parents downloaded.
                    let is_known =
                        location.is_some_and(|location| location != zs::KnownBlock::Queue);

                    Ok::<_, Report>((!is_known).then_some(hash))
                }
            })
            // Keep discovery order when splitting immediate and deferred downloads.
            .buffered(KNOWN_BLOCK_CHECK_CONCURRENCY)
            .try_filter_map(future::ok)
            .try_collect::<IndexSet<_>>()
            .await?;

        // Only eligible responses may supersede another response's candidate.
        // The download set also contains useful work from ineligible responses,
        // so it must not be used to suppress an eligible tip during merging.
        let mut eligible_response_hashes = HashSet::new();
        for (response_tip, response_hashes) in response_candidates {
            // Check the original pair before merging; filtering must not manufacture adjacency.
            if !download_set.contains(&response_tip.tip)
                || !download_set.contains(&response_tip.expected_next)
            {
                continue;
            }

            if !eligible_response_hashes.contains(&response_tip.expected_next) {
                self.prospective_tips
                    .retain(|tip| !response_hashes.contains(&tip.expected_next));
                self.prospective_tips.insert(response_tip);
            }
            eligible_response_hashes.extend(response_hashes);
        }

        debug!(?self.prospective_tips);

        let new_downloads = download_set.len();
        debug!(new_downloads, "queueing new downloads");
        metrics::gauge!("sync.obtain.queued.hash.count").set(new_downloads as f64);

        // security: use the actual number of new downloads from all peers,
        // so the last peer to respond can't toggle our mempool
        self.recent_syncs.push_obtain_tips_length(new_downloads);

        let response = self.request_blocks(download_set).await;

        metrics::histogram!("sync.stage.duration_seconds", "stage" => "obtain_tips")
            .record(stage_start.elapsed().as_secs_f64());

        Self::handle_hash_response(response).map_err(Into::into)
    }

    #[instrument(skip(self))]
    async fn extend_tips(&mut self) -> Result<IndexSet<block::Hash>, Report> {
        let stage_start = std::time::Instant::now();

        let tips = std::mem::take(&mut self.prospective_tips);

        let mut download_set = IndexSet::new();
        let mut peer_hashes = VecDeque::new();
        debug!(tips = ?tips.len(), "trying to extend chain tips");
        for tip in tips {
            debug!(?tip, "asking peers to extend chain tip");
            // A tip whose requests all fail is dropped for good, so ask new peers before giving up.
            for round in 0..EXTEND_TIP_ROUNDS {
                if round > 0 {
                    debug!(
                        ?tip,
                        round, "no peer answered, asking other peers to extend chain tip"
                    );
                }
                let mut answered = false;
                let mut responses = FuturesUnordered::new();
                for attempt in 0..FANOUT {
                    if attempt > 0 {
                        // Let other tasks run, so we're more likely to choose a different peer.
                        //
                        // TODO: move fanouts into the PeerSet, so we always choose different peers (#2214)
                        tokio::task::yield_now().await;
                    }

                    let ready_tip_network = self.tip_network.ready().await;
                    responses.push(tokio::spawn(ready_tip_network.map_err(|e| eyre!(e))?.call(
                        zn::Request::FindBlocks {
                            known_blocks: vec![tip.tip],
                            stop: None,
                        },
                    )));
                }
                while let Some(res) = responses.next().await {
                    match res.expect("panic in spawned extend tips request") {
                        Ok(zn::Response::BlockHashes(hashes)) => {
                            debug!(first = ?hashes.first(), len = ?hashes.len());
                            trace!(?hashes);

                            // Legacy zcashd nodes could prepend an unrelated hash
                            // to their response. Check the first hash against the
                            // previous response, and discard mismatches.
                            let unknown_hashes = match hashes.as_slice() {
                                [expected_hash, rest @ ..]
                                    if expected_hash == &tip.expected_next =>
                                {
                                    rest
                                }
                                // If the first hash doesn't match, retry with the second.
                                [first_hash, expected_hash, rest @ ..]
                                    if expected_hash == &tip.expected_next =>
                                {
                                    debug!(?first_hash,
                                                ?tip.expected_next,
                                                ?tip.tip,
                                                "unexpected first hash, but the second matches: using the hashes after the match");
                                    rest
                                }
                                // An empty list can't be an unrelated advertisement, so it answers.
                                // We ignore these responses.
                                [] => {
                                    answered = true;
                                    continue;
                                }
                                [single_hash] => {
                                    debug!(?single_hash,
                                                ?tip.expected_next,
                                                ?tip.tip,
                                                "discarding response containing a single unexpected hash");
                                    continue;
                                }
                                [first_hash, second_hash, rest @ ..] => {
                                    debug!(?first_hash,
                                                ?second_hash,
                                                rest_len = ?rest.len(),
                                                ?tip.expected_next,
                                                ?tip.tip,
                                                "discarding response that starts with two unexpected hashes");
                                    continue;
                                }
                            };

                            // Unrelated hashes, such as a new block advertisement, aren't an answer.
                            answered = true;

                            if unknown_hashes.is_empty() {
                                debug!(?tip.tip, "response contained no new hashes after the expected overlap");
                                continue;
                            }

                            trace!(?unknown_hashes);

                            if let Some(end) = unknown_hashes.rchunks_exact(2).next() {
                                let new_tip = CheckedTip {
                                    tip: end[0],
                                    expected_next: end[1],
                                };

                                // Make sure we get the same tips, regardless of the
                                // order of peer responses
                                if !download_set.contains(&new_tip.expected_next) {
                                    debug!(
                                    ?new_tip,
                                    "adding new prospective tip, and removing any existing tips \
                                    in the new block hash list",
                                );
                                    self.prospective_tips
                                        .retain(|t| !unknown_hashes.contains(&t.expected_next));
                                    self.prospective_tips.insert(new_tip);
                                } else {
                                    debug!(
                                        ?new_tip,
                                        "discarding prospective tip: already in download set"
                                    );
                                }
                            } else {
                                debug!("downloading response that extends only one block");
                            }

                            let prev_download_len = download_set.len();
                            download_set.extend(unknown_hashes);
                            let new_download_len = download_set.len();
                            let new_hashes = new_download_len - prev_download_len;
                            debug!(new_hashes, "added hashes to download set");
                            metrics::histogram!("sync.extend.response.hash.count")
                                .record(new_hashes as f64);
                            let known_hashes = hashes.len() - unknown_hashes.len();
                            peer_hashes.push_back(hashes.into_iter().skip(known_hashes));
                        }
                        Ok(_) => unreachable!("network returned wrong response"),
                        // We ignore this error because we made multiple fanout requests.
                        // Peers send nothing when they have no new hashes, so timeouts are expected at the tip.
                        Err(error) => debug!(%error, "tip request failed"),
                    }
                }
                if answered {
                    break;
                }
            }
        }

        let new_downloads = download_set.len();
        debug!(new_downloads, "queueing new downloads");
        metrics::gauge!("sync.extend.queued.hash.count").set(new_downloads as f64);

        // security: use the actual number of new downloads from all peers,
        // so the last peer to respond can't toggle our mempool
        self.recent_syncs.push_extend_tips_length(new_downloads);

        interleave_peer_hashes(&mut download_set, peer_hashes);
        let response = self.request_blocks(download_set).await;

        metrics::histogram!("sync.stage.duration_seconds", "stage" => "extend_tips")
            .record(stage_start.elapsed().as_secs_f64());

        Self::handle_hash_response(response).map_err(Into::into)
    }

    /// Download and verify the genesis block, if it isn't currently known to
    /// our node.
    async fn request_genesis(&mut self) -> Result<(), Report> {
        // Due to Bitcoin protocol limitations, we can't request the genesis
        // block using our standard tip-following algorithm:
        //  - getblocks requires at least one hash
        //  - responses start with the block *after* the requested block, and
        //  - the genesis hash is used as a placeholder for "no matches".
        //
        // So we just download and verify the genesis block here.
        while !self.state_contains(self.genesis_hash).await? {
            info!("starting genesis block download and verify");

            let response = match timeout(SYNC_RESTART_DELAY, self.request_genesis_once()).await {
                Ok(response) => Ok(response),
                Err(_) => Err(self.genesis_timeout()),
            };

            // 3 layers of results is not ideal, but we need the timeout on the outside.
            match response {
                Ok(Ok(Ok(response))) => self
                    .handle_block_response(Ok(response))
                    .expect("never returns Err for Ok"),
                // Handle fatal errors
                Ok(Err(fatal_error)) => Err(fatal_error)?,
                // Handle timeouts and block errors
                Err(error) | Ok(Ok(Err(error))) => {
                    // TODO: exit syncer on permanent service errors (NetworkError, VerifierError)
                    if Self::should_restart_sync(&error) {
                        warn!(
                            ?error,
                            "could not download or verify genesis block, retrying"
                        );
                    } else {
                        info!(
                            ?error,
                            "temporary error downloading or verifying genesis block, retrying"
                        );
                    }

                    tokio::time::sleep(GENESIS_TIMEOUT_RETRY).await;
                }
            }
        }

        Ok(())
    }

    /// Try to download and verify the genesis block once.
    ///
    /// Fatal errors are returned in the outer result, temporary errors in the inner one.
    async fn request_genesis_once(
        &mut self,
    ) -> Result<Result<(Height, block::Hash), BlockDownloadVerifyError>, Report> {
        let response = self.queue_block(self.genesis_hash).await;
        Self::handle_response(response).map_err(|e| eyre!(e))?;
        self.update_metrics();

        let response = self
            .downloads
            .next()
            .await
            .expect("downloads is nonempty")
            .inspect_err(|error| self.count_block_error(error));
        self.update_metrics();

        Ok(response)
    }

    /// Queue download and verify tasks for each block that isn't currently known to our node.
    ///
    /// TODO: turn obtain and extend tips into a separate task, which sends hashes via a channel?
    async fn request_blocks(
        &mut self,
        mut hashes: IndexSet<block::Hash>,
    ) -> Result<IndexSet<block::Hash>, BlockDownloadVerifyError> {
        let lookahead_limit = self.lookahead_limit();

        debug!(
            hashes.len = hashes.len(),
            ?lookahead_limit,
            "requesting blocks",
        );

        // Missing blocks keep their slots until their bounded retries can be queued.
        let capacity = lookahead_limit
            .saturating_sub(self.downloads.in_flight())
            .saturating_sub(self.reobtain_hashes.len());
        let extra_hashes = if hashes.len() > capacity {
            hashes.split_off(capacity)
        } else {
            IndexSet::new()
        };

        // Dispatch blocks with duplicate-tolerant error handling.
        // DuplicateBlockQueuedForDownload is caught and skipped instead of
        // propagating — this prevents dropping unprocessed hashes from the
        // batch, which would create frontier gaps and stalls (#5709).
        // AlreadyRejected is skipped the same way.
        for hash in hashes.into_iter() {
            match self.queue_block(hash).await {
                Ok(()) => {}
                Err(BlockDownloadVerifyError::DuplicateBlockQueuedForDownload { .. }) => {
                    debug!("block request was already queued, continuing");
                }
                Err(BlockDownloadVerifyError::AlreadyRejected { .. }) => {
                    debug!("block already failed validation after early relay, continuing");
                }
                Err(error) => return Err(error),
            }
        }

        Ok(extra_hashes)
    }

    /// The configured lookahead limit, including room to finish the final checkpoint before
    /// switching to full verification.
    fn lookahead_limit(&self) -> usize {
        let max_checkpoint_height: usize = self
            .max_checkpoint_height
            .0
            .try_into()
            .expect("fits in usize");

        // When the state is empty, we want to verify using checkpoints
        let verified_height: usize = self
            .latest_chain_tip
            .best_tip_height()
            .unwrap_or(Height(0))
            .0
            .try_into()
            .expect("fits in usize");

        if verified_height >= max_checkpoint_height {
            self.full_verify_concurrency_limit
        } else if max_checkpoint_height - verified_height
            <= self.checkpoint_verify_concurrency_limit
        {
            // Pending checkpoint blocks cannot finish until the whole range arrives. Reserve
            // its remaining distance, not just the portion present in the latest hash batch.
            let checkpoint_hashes = max_checkpoint_height - verified_height;

            self.full_verify_concurrency_limit + checkpoint_hashes
        } else {
            self.checkpoint_verify_concurrency_limit
        }
    }

    /// Handles a response for a requested block.
    ///
    /// See [`Self::handle_response`] for more details.
    #[allow(unknown_lints)]
    fn handle_block_response(
        &mut self,
        response: Result<(Height, block::Hash), BlockDownloadVerifyError>,
    ) -> Result<(), BlockDownloadVerifyError> {
        if let Err(error) = &response {
            self.count_block_error(error);
        }

        match response {
            Ok((height, hash)) => {
                trace!(?height, ?hash, "verified and committed block to state");

                // The block arrived, so forget any re-request bookkeeping for it.
                self.reobtain_hashes.shift_remove(&hash);
                self.block_reobtain_retries.remove(&hash);
                self.utxo_race_drops = 0;

                return Ok(());
            }

            Err(
                ref verify_error @ BlockDownloadVerifyError::Invalid {
                    ref error,
                    advertiser_addr: Some(advertiser_addr),
                    ..
                },
            ) if error.misbehavior_score() != 0 => {
                let _ = self.misbehavior_sender.try_send(zn::MisbehaviorReport::new(
                    advertiser_addr,
                    error.misbehavior_score(),
                    verify_error.to_string(),
                ));
            }

            Err(
                ref verify_error @ BlockDownloadVerifyError::InvalidHeight {
                    advertiser_addr: Some(advertiser_addr),
                    ..
                },
            ) => {
                let _ = self.misbehavior_sender.try_send(zn::MisbehaviorReport::new(
                    advertiser_addr,
                    100,
                    verify_error.to_string(),
                ));
            }

            // The downloader checked the served body against the header of the requested block
            // hash, so it is a forgery whatever block the peer has (GHSA-g9rc-89v4-hhvf).
            Err(
                ref verify_error @ BlockDownloadVerifyError::BodyHeaderMismatch {
                    advertiser_addr: Some(advertiser_addr),
                    ..
                },
            ) => {
                let _ = self.misbehavior_sender.try_send(zn::MisbehaviorReport::new(
                    advertiser_addr,
                    100,
                    verify_error.to_string(),
                ));
            }

            // The downloader only sets `advertiser_addr` here when Zebra already holds the parent
            // header and it proves the body's claimed height wrong. A peer can answer with a
            // canonical header and a rewritten coinbase height because the initial hash check does
            // not recompute the header's commitment to the body's authorizing data
            // (GHSA-g95h-hw6g-pvgv). Peers that serve genuinely old blocks arrive unattributed and
            // fall through unscored. Score only a parent-proven rewrite.
            Err(
                ref verify_error @ BlockDownloadVerifyError::BehindTipHeightLimit {
                    advertiser_addr: Some(advertiser_addr),
                    ..
                },
            ) => {
                let _ = self.misbehavior_sender.try_send(zn::MisbehaviorReport::new(
                    advertiser_addr,
                    100,
                    format!("parent header contradicts coinbase height: {verify_error}"),
                ));
            }

            // `AboveLookaheadHeightLimit` deliberately falls through unscored, and must
            // stay that way (GHSA-qhr3-cvch-5fh2): `FindBlocks` responses carry no
            // address, so the follow-up request goes to an independently chosen, honest
            // peer that served the block but did not choose its height. Scoring it let a
            // malicious `FindBlocks` responder evict honest peers throughout IBD. Unlike
            // the behind-tip sibling advisory, the block here is genuine, so there is no
            // local proof of forgery to re-attribute with. Do not add scoring back.
            Err(_) => {}
        };

        // A hash the syncer still needs, whose download did not produce a usable block, is
        // otherwise dropped here and only rediscovered by a later sync round. Re-queue it for the
        // next sync round, bounded by `MAX_BLOCK_REOBTAIN_RETRIES`:
        // - `DownloadFailed`: no peer delivered the block, which wedges the checkpoint
        //   frontier until the verify timeout (#5709). This includes `NotFound`, and other
        //   download failures, which no longer restart the sync.
        // - `DownloadTimedOut`: no peer delivered the block within the download round. One hedged
        //   request can already have failed with `NotFound` while its sibling was still waiting.
        // - `BehindTipHeightLimit`: the body was not a usable block for this hash, so the hash is
        //   still missing (GHSA-g95h-hw6g-pvgv). This re-request runs whether or not the peer could
        //   be attributed, and covers the window before a score reaches the address book, which
        //   only applies misbehavior reports in batches.
        // - UTXO races (#11168): the block was never rejected, and the state parks its
        //   children until it arrives, so re-request it instead of waiting for a tip walk.
        // - Other body validation failures, including bad Merkle roots and transaction proofs:
        //   a different body can still satisfy the same header, so retry the hash before giving up.
        // - `Invalid` with a mismatched authorizing data commitment: the block itself is fine, only
        //   the served body was forged, so the hash is still valid and still wanted. The ban for
        //   the serving peer is sent to the address book right away, but the first re-request can
        //   still reach the same peer before the ban does; `MAX_BLOCK_REOBTAIN_RETRIES` bounds
        //   that.
        // - `Invalid` because an ancestor had a mismatched authorizing data commitment: the state
        //   rejects queued descendants along with the forged ancestor, but their hashes are still
        //   wanted, and the peers that served them are not scored.
        // - `Invalid` because a block verifier found that the body doesn't match its header, such
        //   as a rewritten coinbase height (GHSA-g9rc-89v4-hhvf): like a mismatched authorizing
        //   data commitment, only the served body was forged, and the serving peer is scored.
        // - `BodyHeaderMismatch`: the downloader was going to drop the block for its height, or
        //   use it to pause or resume downloads, but found that the body doesn't match its header,
        //   so the same applies.
        // - `Invalid` because a verifier queue was full: the block might be valid. Re-request it
        //   a bounded number of times, then restart to rediscover it instead of silently stalling.
        // Header and unrelated contextual failures are excluded: changing the body cannot fix them.
        let reobtain_hash = match &response {
            Err(BlockDownloadVerifyError::DownloadFailed { hash, .. }) => Some(*hash),
            Err(BlockDownloadVerifyError::DownloadTimedOut { hash }) => Some(*hash),
            Err(BlockDownloadVerifyError::BehindTipHeightLimit { hash, .. }) => Some(*hash),
            Err(BlockDownloadVerifyError::BodyHeaderMismatch { hash, .. }) => Some(*hash),
            Err(e @ BlockDownloadVerifyError::Invalid { hash, .. })
                if Self::is_utxo_lookup_timeout(e) =>
            {
                Some(*hash)
            }
            Err(BlockDownloadVerifyError::Invalid { error, hash, .. })
                if error.is_auth_commitment_mismatch()
                    || error.is_descendant_of_auth_commitment_mismatch()
                    || error.is_body_header_mismatch()
                    || Self::is_block_body_error(error) =>
            {
                Some(*hash)
            }
            Err(e @ BlockDownloadVerifyError::ValidationRequestError { hash, .. })
                if Self::is_post_checkpoint_verify_timeout(e) =>
            {
                Some(*hash)
            }
            Err(e @ BlockDownloadVerifyError::Invalid { hash, .. }) if Self::is_queue_full(e) => {
                Some(*hash)
            }
            _ => None,
        };

        if let Some(hash) = reobtain_hash {
            let attempts = self.block_reobtain_retries.entry(hash).or_insert(0);
            if *attempts < MAX_BLOCK_REOBTAIN_RETRIES {
                *attempts += 1;
                self.reobtain_hashes.insert(hash);
                debug!(
                    ?hash,
                    attempts = *attempts,
                    "re-queueing missing block for re-download"
                );
            } else {
                debug!(?hash, "missing block exceeded re-download retries");
                self.block_reobtain_retries.remove(&hash);
                if response.as_ref().is_err_and(Self::is_queue_full) {
                    return response.map(|_| ());
                }
            }
        }

        // A UTXO race resolves as soon as the parent commits. A whole lookahead wave of
        // timeouts with no commit isn't the race, so restart instead of draining the batch.
        if let Err(error) = &response {
            if Self::is_utxo_lookup_timeout(error) {
                self.utxo_race_drops += 1;
                if self.utxo_race_drops
                    >= self
                        .full_verify_concurrency_limit
                        .max(MIN_UTXO_RACE_DROPS_BEFORE_RESTART)
                {
                    warn!(
                        drops = self.utxo_race_drops,
                        "no block verified across a full wave of UTXO lookup timeouts, restarting sync"
                    );
                    return response.map(|_| ());
                }
            }
        }

        Self::handle_response(response)
    }

    /// Returns `true` for the `AwaitUtxo` timeout that `should_restart_sync` exempts (#11168).
    fn is_utxo_lookup_timeout(e: &BlockDownloadVerifyError) -> bool {
        matches!(
            e,
            BlockDownloadVerifyError::Invalid {
                error: RouterError::Block { source },
                ..
            } if matches!(
                **source,
                VerifyBlockError::Transaction(TransactionError::TransparentInputNotFound)
            )
        )
    }

    /// Returns `true` for the short post-final-checkpoint verify timeout (#5125) that
    /// `should_restart_sync` exempts; the 8-minute tower timeout is a different type.
    fn is_post_checkpoint_verify_timeout(e: &BlockDownloadVerifyError) -> bool {
        matches!(
            e,
            BlockDownloadVerifyError::ValidationRequestError { error, .. }
                if error.is::<tokio::time::error::Elapsed>()
        )
    }

    /// Returns `true` if the verifier dropped a block because its queue was full.
    ///
    /// The block might be valid, and Zebra might need it, so `should_restart_sync` exempts it,
    /// and the syncer requests it again a few times.
    fn is_queue_full(e: &BlockDownloadVerifyError) -> bool {
        match e {
            BlockDownloadVerifyError::Invalid {
                error: RouterError::Checkpoint { source },
                ..
            } => matches!(**source, VerifyCheckpointError::QueuedLimit),
            BlockDownloadVerifyError::Invalid {
                error: RouterError::Block { source },
                ..
            } => matches!(
                **source,
                VerifyBlockError::Commit(zs::CommitBlockError::OrphanQueueFull)
            ),
            _ => false,
        }
    }

    /// Returns a bounded label for a block download or verify error, for metrics and logs.
    fn block_error_kind(e: &BlockDownloadVerifyError) -> &'static str {
        use BlockDownloadVerifyError::*;

        match e {
            Invalid { error, .. } if error.is_duplicate_request() => "already_verified",
            Invalid { error, .. }
                if error.is_auth_commitment_mismatch()
                    || error.is_descendant_of_auth_commitment_mismatch() =>
            {
                "auth_commitment_mismatch"
            }
            Invalid { error, .. } if error.is_body_header_mismatch() => "body_header_mismatch",
            e if Self::is_utxo_lookup_timeout(e) => "utxo_lookup_timeout",
            e if Self::is_post_checkpoint_verify_timeout(e) => "final_checkpoint_verify_timeout",
            e if Self::is_queue_full(e) => "queue_full",
            Invalid { .. } => "invalid",
            ValidationRequestError { error, .. }
                if error.is::<tower::timeout::error::Elapsed>() =>
            {
                "verify_timeout"
            }
            ValidationRequestError { .. } => "validation_request",
            DownloadFailed { error, .. } if is_not_found(error.as_ref()) => "not_found",
            DownloadFailed { .. } => "download_failed",
            DownloadTimedOut { .. } => "download_timed_out",
            AboveLookaheadHeightLimit { .. } => "above_lookahead_limit",
            BehindTipHeightLimit { .. } => "behind_tip",
            InvalidHeight { .. } => "invalid_height",
            BodyHeaderMismatch { .. } => "body_header_mismatch",
            DuplicateBlockQueuedForDownload { .. } => "duplicate_queued",
            AlreadyRejected { .. } => "already_rejected",
            CancelledDuringDownload { .. }
            | CancelledAwaitingVerifierReadiness { .. }
            | CancelledDuringVerification { .. } => "cancelled",
            NetworkServiceError { .. } => "network_service",
            VerifierServiceError { .. } => "verifier_service",
            Timeout => "network_ready_timeout",
            GenesisTimeout => "genesis_timeout",
        }
    }

    /// Queues `hash` for download and verification, which can wait for network capacity.
    ///
    /// Publishes the downloads before that wait. A block that is already queued isn't counted as
    /// an error, because the syncer ignores that error: it happens when a timed-out genesis
    /// attempt or an earlier round left the block queued. Neither is a rejected early relay block,
    /// because its failure was already counted.
    async fn queue_block(&mut self, hash: block::Hash) -> Result<(), BlockDownloadVerifyError> {
        self.update_metrics();

        let result = self.downloads.download_and_verify(hash).await;

        match &result {
            Ok(())
            | Err(BlockDownloadVerifyError::DuplicateBlockQueuedForDownload { .. })
            | Err(BlockDownloadVerifyError::AlreadyRejected { .. }) => {}
            Err(error) => self.count_block_error(error),
        }

        result
    }

    /// Counts a block whose wait for network capacity an enclosing timeout cancelled, as the
    /// network readiness timeout it would have reached, and returns whether there was one.
    fn count_cancelled_network_wait(&mut self) -> bool {
        let cancelled = self.downloads.take_cancelled_network_wait();
        if cancelled {
            self.count_block_error(&BlockDownloadVerifyError::Timeout);
        }

        cancelled
    }

    /// Returns the error for a sync stage that its timeout cancelled, as `reason`, or as a block
    /// error if the stage was waiting for network capacity, which also counts that block.
    fn stage_timeout_error(
        &mut self,
        reason: RestartReason,
        elapsed: tokio::time::error::Elapsed,
    ) -> RestartError {
        if self.count_cancelled_network_wait() {
            Self::block_restart_error(BlockDownloadVerifyError::Timeout)
        } else {
            RestartError::new(reason, elapsed)
        }
    }

    /// Returns the error for a genesis attempt that the genesis timeout cancelled, and counts it
    /// if the block was still waiting for network capacity.
    fn genesis_timeout(&mut self) -> BlockDownloadVerifyError {
        if self.count_cancelled_network_wait() {
            BlockDownloadVerifyError::Timeout
        } else {
            BlockDownloadVerifyError::GenesisTimeout
        }
    }

    /// Counts the errors of downloads that finished without the syncer reading their results,
    /// before a restart drops them.
    fn count_finished_block_errors(&mut self) {
        while let Some(Some(response)) = self.downloads.next().now_or_never() {
            if let Err(error) = response {
                self.count_block_error(&error);
            }
        }
    }

    /// Counts a block that failed to queue, download, or verify.
    fn count_block_error(&self, error: &BlockDownloadVerifyError) {
        metrics::counter!("sync.block.error.count", "kind" => Self::block_error_kind(error))
            .increment(1);
    }

    /// Wraps an error from obtaining or extending tips, which also queue the blocks they find, so
    /// a block that failed to queue is reported as a block error.
    fn tips_restart_error(reason: RestartReason, error: Report) -> RestartError {
        match error.downcast::<BlockDownloadVerifyError>() {
            Ok(error) => Self::block_restart_error(error),
            Err(error) => RestartError::new(reason, error),
        }
    }

    /// Wraps a block error that restarts the sync.
    fn block_restart_error(error: BlockDownloadVerifyError) -> RestartError {
        RestartError {
            reason: RestartReason::BlockError,
            kind: Some(Self::block_error_kind(&error)),
            error: error.into(),
        }
    }

    /// Handles a response to block hash submission, passing through any extra hashes.
    ///
    /// See [`Self::handle_response`] for more details.
    #[allow(unknown_lints)]
    fn handle_hash_response(
        response: Result<IndexSet<block::Hash>, BlockDownloadVerifyError>,
    ) -> Result<IndexSet<block::Hash>, BlockDownloadVerifyError> {
        match response {
            Ok(extra_hashes) => Ok(extra_hashes),
            Err(_) => Self::handle_response(response).map(|()| IndexSet::new()),
        }
    }

    /// Handles a response to a syncer request.
    ///
    /// Returns `Ok` if the request was successful, or if an expected error occurred,
    /// so that the synchronization can continue normally.
    ///
    /// Returns `Err` if an unexpected error occurred, to force the synchronizer to restart.
    #[allow(unknown_lints)]
    fn handle_response<T>(
        response: Result<T, BlockDownloadVerifyError>,
    ) -> Result<(), BlockDownloadVerifyError> {
        match response {
            Ok(_t) => Ok(()),
            Err(error) => {
                // TODO: exit syncer on permanent service errors (NetworkError, VerifierError)
                if Self::should_restart_sync(&error) {
                    Err(error)
                } else {
                    Ok(())
                }
            }
        }
    }

    /// Returns `true` if the hash is present in the state, and `false`
    /// if the hash is not present in the state.
    ///
    /// Blocks that are only queued in the state, waiting for their parent, are treated as not
    /// present. A sync restart cancels in-flight downloads, so the parent of a queued block may
    /// never arrive unless the syncer downloads it again along with its queued children. If the
    /// syncer skipped queued blocks, discovery could lose the continuation needed to recover
    /// their missing parents. Re-submitting a queued block is harmless: the block verifier rejects
    /// it as a duplicate, which doesn't restart the sync.
    pub(crate) async fn state_contains(&mut self, hash: block::Hash) -> Result<bool, Report> {
        match self
            .state
            .ready()
            .await
            .map_err(|e| eyre!(e))?
            .call(zebra_state::Request::KnownBlock(hash))
            .await
            .map_err(|e| eyre!(e))?
        {
            zs::Response::KnownBlock(loc) => {
                Ok(loc.is_some_and(|loc| loc != zs::KnownBlock::Queue))
            }
            _ => unreachable!("wrong response to known block request"),
        }
    }

    fn update_metrics(&mut self) {
        let in_flight = self.downloads.in_flight();

        metrics::gauge!("sync.prospective_tips.len",).set(self.prospective_tips.len() as f64);
        metrics::gauge!("sync.downloads.in_flight",).set(in_flight as f64);

        self.diagnostics.send_modify(|diagnostics| {
            diagnostics.in_flight = in_flight;
        });
    }

    /// Returns true for failures specific to the block, rather than verifier, state, or shutdown
    /// failures.
    fn is_block_validation_error(error: &RouterError) -> bool {
        let invalid_commit = |error: &zs::CommitBlockError| {
            let zs::CommitBlockError::ValidateContextError(error) = error else {
                return false;
            };
            let mut error = error.as_ref();
            while let zs::ValidateContextError::AncestorRejected { source, .. } = error {
                error = source.as_ref();
            }
            !matches!(
                error,
                zs::ValidateContextError::NotReadyToBeCommitted { .. }
                    | zs::ValidateContextError::NoteCommitmentTreeError(_)
                    | zs::ValidateContextError::HistoryTreeError(_)
            )
        };
        let error = match error {
            RouterError::Block { source } => source.as_ref(),
            RouterError::Checkpoint { source } => match source.as_ref() {
                VerifyCheckpointError::VerifyBlock(error) => error,
                VerifyCheckpointError::CoinbaseHeight { .. }
                | VerifyCheckpointError::UnexpectedSideChain { .. }
                // Competing blocks at one height, or a block at or below the final checkpoint
                // after it has been verified.
                | VerifyCheckpointError::QueuedLimit
                | VerifyCheckpointError::Finished => return true,
                VerifyCheckpointError::CommitCheckpointVerified(error) => {
                    return error
                        .downcast_ref::<zs::CommitCheckpointVerifiedError>()
                        .is_some_and(|error| invalid_commit(error.inner()));
                }
                _ => return false,
            },
        };
        match error {
            VerifyBlockError::Block {
                source: BlockError::Other(_),
            } => false,
            // `Other` is the Orchard-disable rejection on the block path; its input-alignment
            // error is mempool-only. `FrozenShieldedPool`, the shielded pool freeze rejection, is
            // a block validation error in the same way.
            VerifyBlockError::Block {
                source: BlockError::Transaction(error),
            }
            | VerifyBlockError::Transaction(error) => !matches!(
                error,
                TransactionError::InternalDowncastError(_)
                    | TransactionError::CoinbaseConstruction(_)
                    | TransactionError::ValidateMempoolLockTimeError(_)
                    | TransactionError::ValidateContextError(_)
            ),
            VerifyBlockError::Block { .. }
            | VerifyBlockError::Equihash { .. }
            | VerifyBlockError::Time(_)
            | VerifyBlockError::Subsidy(_) => true,
            VerifyBlockError::Commit(error) => invalid_commit(error),
            _ => false,
        }
    }

    /// Returns true for body validation failures that do not invalidate the requested header hash.
    fn is_block_body_error(error: &RouterError) -> bool {
        if !Self::is_block_validation_error(error) {
            return false;
        }
        let error = match error {
            RouterError::Block { source } => source.as_ref(),
            RouterError::Checkpoint { source } => match source.as_ref() {
                VerifyCheckpointError::VerifyBlock(error) => error,
                VerifyCheckpointError::CoinbaseHeight { .. } => return true,
                _ => return false,
            },
        };
        match error {
            VerifyBlockError::Block { source } => !matches!(
                source,
                BlockError::AlreadyInChain(..)
                    | BlockError::InvalidDifficulty(..)
                    | BlockError::TargetDifficultyLimit(..)
                    | BlockError::DifficultyFilter(..)
            ),
            VerifyBlockError::Transaction(_) | VerifyBlockError::Subsidy(_) => true,
            _ => false,
        }
    }

    /// Return if the sync should be restarted based on the given error
    /// from the block downloader and verifier stream.
    fn should_restart_sync(e: &BlockDownloadVerifyError) -> bool {
        match e {
            // Structural matches: downcasts
            BlockDownloadVerifyError::Invalid { error, .. } if error.is_duplicate_request() => {
                debug!(error = ?e, "block was already verified or committed, possibly from a previous sync run, continuing");
                false
            }
            BlockDownloadVerifyError::Invalid { error, .. }
                if error.is_auth_commitment_mismatch() =>
            {
                debug!(
                    error = ?e,
                    "served block body did not match the authorizing data commitment in its \
                     header: the block hash is still valid and is re-requested, and the serving \
                     peer is scored, continuing"
                );
                false
            }
            BlockDownloadVerifyError::Invalid { error, .. }
                if error.is_descendant_of_auth_commitment_mismatch() =>
            {
                debug!(
                    error = ?e,
                    "an ancestor's served body did not match the authorizing data commitment in \
                     its header: this block hash is still valid and is re-requested, continuing"
                );
                false
            }
            BlockDownloadVerifyError::Invalid { error, .. } if error.is_body_header_mismatch() => {
                debug!(
                    error = ?e,
                    "served block body did not match its header: the block hash is still valid \
                     and is re-requested, and the serving peer is scored, continuing"
                );
                false
            }
            // An `AwaitUtxo` timeout: the spent output is usually in a recent block whose
            // commit a restart would cancel, looping near the tip (#11168, #11132).
            e if Self::is_utxo_lookup_timeout(e) => {
                debug!(error = ?e, "block spends an output that is not in our state yet, re-requesting, continuing");
                false
            }
            // A peer can fill a verifier queue with blocks Zebra can't use, so a restart could
            // cancel the downloads that would drain it.
            e if Self::is_queue_full(e) => {
                debug!(error = ?e, "block verifier queue was full, re-requesting, continuing");
                false
            }

            // Structural matches: direct
            BlockDownloadVerifyError::CancelledDuringDownload { .. }
            | BlockDownloadVerifyError::CancelledDuringVerification { .. } => {
                debug!(error = ?e, "block verification was cancelled, continuing");
                false
            }
            BlockDownloadVerifyError::BehindTipHeightLimit { .. } => {
                debug!(
                    error = ?e,
                    "block height is behind the current state tip: re-requesting the hash, \
                     and scoring the peer if the body contradicts the parent we hold, continuing"
                );
                false
            }
            BlockDownloadVerifyError::AboveLookaheadHeightLimit { .. } => {
                debug!(
                    error = ?e,
                    "block height is above the lookahead limit, \
                     dropping the block and continuing sync"
                );
                false
            }
            BlockDownloadVerifyError::InvalidHeight { .. } => {
                debug!(
                    error = ?e,
                    "block has no valid height, \
                     dropping the block and continuing sync"
                );
                false
            }
            BlockDownloadVerifyError::BodyHeaderMismatch { .. } => {
                debug!(
                    error = ?e,
                    "served block body did not match its header: the block hash is still valid \
                     and is re-requested, and the serving peer is scored, continuing"
                );
                false
            }
            BlockDownloadVerifyError::DuplicateBlockQueuedForDownload { .. } => {
                debug!(
                    error = ?e,
                    "queued duplicate block hash for download, \
                     assuming the syncer will eventually resolve duplicates, continuing"
                );
                false
            }
            BlockDownloadVerifyError::AlreadyRejected { .. } => {
                debug!(
                    error = ?e,
                    "block already failed validation after early relay, \
                     not downloading it again, continuing"
                );
                false
            }

            BlockDownloadVerifyError::DownloadFailed { ref error, .. }
                if is_not_found(error.as_ref()) =>
            {
                // Covers these errors:
                // - NotFoundResponse
                // - NotFoundRegistry
                //
                // TODO: improve this by checking the type (#2908)
                //       restart after a certain number of NotFound errors?
                debug!(error = ?e, "block was not found, possibly from a peer that doesn't have the block yet, continuing");
                false
            }
            BlockDownloadVerifyError::DownloadTimedOut { .. } => {
                debug!(error = ?e, "no peer delivered the block within the download round, re-requesting, continuing");
                false
            }

            // The short post-final-checkpoint verify timeout is a UTXO race (#5125), not an
            // invalid block; the 8-minute tower timeout stays in the catch-all (#5709).
            e if Self::is_post_checkpoint_verify_timeout(e) => {
                debug!(error = ?e, "initial fully verified block timed out waiting for its parent's outputs, re-requesting, continuing");
                false
            }

            // A failed block does not imply that unrelated pending blocks are invalid, so keep
            // their progress. Header and unrelated contextual failures are dropped; body
            // failures and failed downloads are re-requested a bounded number of times.
            BlockDownloadVerifyError::Invalid { error, .. }
                if Self::is_block_validation_error(error) =>
            {
                debug!(error = ?e, "block validation failed, continuing sync");
                false
            }
            BlockDownloadVerifyError::DownloadFailed { .. } => {
                debug!(error = ?e, "dropping failed block and continuing sync");
                false
            }

            _ => {
                // download_and_verify downcasts errors from the block verifier
                // into VerifyChainError, and puts the result inside one of the
                // BlockDownloadVerifyError enumerations. This downcast could
                // become incorrect e.g. after some refactoring, and it is difficult
                // to write a test to check it. The test below is a best-effort
                // attempt to catch if that happens and log it.
                //
                // TODO: add a proper test and remove this
                // https://github.com/ZcashFoundation/zebra/issues/2909
                let err_str = format!("{e:?}");
                if err_str.contains("NotFound") {
                    error!(?e,
                        "a BlockDownloadVerifyError that should have been filtered out was detected, \
                        which possibly indicates a programming error in the downcast inside \
                        zebrad::components::sync::downloads::Downloads::download_and_verify"
                    )
                }

                warn!(
                    ?e,
                    kind = Self::block_error_kind(e),
                    "error downloading and verifying block"
                );
                true
            }
        }
    }
}
