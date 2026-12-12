//! Transaction downloader and verifier.
//!
//! The main struct [`Downloads`] allows downloading and verifying transactions.
//! It is used by the mempool to get transactions into it. It is also able to
//! just verify transactions that were directly pushed.
//!
//! The verification itself is done by the [`zebra_consensus`] crate.
//!
//! Verified transactions are returned to the caller in [`Downloads::poll_next`].
//! This is in contrast to the block downloader and verifiers which don't
//! return anything and forward the verified blocks to the state themselves.
//!
//! # Correctness
//!
//! The mempool downloader doesn't send verified transactions to the [`Mempool`]
//! service. So Zebra must spawn a task that regularly polls the downloader for
//! ready transactions. (To ensure that transactions propagate across the entire
//! network in each 75s block interval, the polling interval should be around
//! 5-10 seconds.)
//!
//! Polling the downloader from [`Mempool::poll_ready`] is not sufficient.
//! [`Service::poll_ready`] is only called when there is a service request.
//! But we want to download and gossip transactions,
//! even when there are no other service requests.
//!
//! [`Mempool`]: super::Mempool
//! [`Mempool::poll_ready`]: super::Mempool::poll_ready
use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use futures::{
    future::TryFutureExt,
    ready,
    stream::{FuturesUnordered, Stream},
    FutureExt,
};
use pin_project::{pin_project, pinned_drop};
use thiserror::Error;
use tokio::{
    sync::{mpsc, oneshot, Notify},
    task::JoinHandle,
};
use tower::{Service, ServiceExt};
use tracing::Instrument;

use zebra_chain::{
    block::{self, Height},
    parameters::NetworkUpgrade,
    transaction::{self, UnminedTxId, VerifiedUnminedTx},
    transparent,
};
use zebra_consensus::transaction as tx;
use zebra_network::{self as zn, PeerSocketAddr};
use zebra_node_services::mempool::{Gossip, NonRetryableError};
use zebra_state::{self as zs, CloneError};

use crate::components::{
    mempool::crawler::RATE_LIMIT_DELAY,
    sync::{BLOCK_DOWNLOAD_TIMEOUT, BLOCK_VERIFY_TIMEOUT},
};

use super::{
    config::{ShieldedPool, DEFAULT_MAX_DATACARRIER_BYTES},
    storage::{check_standard_outputs, NonStandardTransactionError},
    MempoolError,
};

type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Controls how long we wait for a transaction download request to complete.
///
/// This is currently equal to [`BLOCK_DOWNLOAD_TIMEOUT`] for
/// consistency, even though parts of the rationale used for defining the value
/// don't apply here (e.g. we can drop transactions hashes when the queue is full).
pub(crate) const TRANSACTION_DOWNLOAD_TIMEOUT: Duration = BLOCK_DOWNLOAD_TIMEOUT;

/// Controls how long we wait for a transaction verify request to complete.
///
/// This is currently equal to [`BLOCK_VERIFY_TIMEOUT`] for
/// consistency.
///
/// This timeout may lead to denial of service, which will be handled in
/// [#2694](https://github.com/ZcashFoundation/zebra/issues/2694)
pub(crate) const TRANSACTION_VERIFY_TIMEOUT: Duration = BLOCK_VERIFY_TIMEOUT;

/// The maximum number of concurrent inbound download and verify tasks.
///
/// We expect the mempool crawler to download and verify most mempool transactions, so this bound
/// can be small. But it should be at least the default `network.peerset_initial_target_size` config,
/// to avoid disconnecting peers on startup.
///
/// ## Security
///
/// We use a small concurrency limit, to prevent memory denial-of-service
/// attacks.
///
/// The maximum transaction size is 2 million bytes. A deserialized malicious
/// transaction with ~225_000 transparent outputs can take up 9MB of RAM.
/// (See #1880 for more details.)
///
/// Malicious transactions will eventually timeout or fail validation.
/// Once validation fails, the transaction is dropped, and its memory is deallocated.
///
/// Since Zebra keeps an `inv` index, inbound downloads for malicious transactions
/// will be directed to the malicious node that originally gossiped the hash.
/// Therefore, this attack can be carried out by a single malicious node.
//
// TODO: replace with the configured value of network.peerset_initial_target_size
pub const MAX_INBOUND_CONCURRENCY: usize = 500;

/// The maximum number of concurrent inbound download tasks attributable to a
/// single advertising peer.
///
/// Caps how many slots of [`MAX_INBOUND_CONCURRENCY`] one peer's `Inv`
/// advertisements can occupy, so a single peer cannot saturate the global
/// queue with fake txids and deny gossip-path mempool admission for honest
/// peers. See `GHSA-4fc2-h7jh-287c`. Crawler-driven and locally-pushed
/// transactions have no source peer and are not counted against the cap.
pub const MAX_INBOUND_CONCURRENCY_PER_PEER: usize = 5;

/// A marker struct for the oneshot channels which cancel a pending download and verify.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct CancelDownloadAndVerify;

/// Errors that can occur while downloading and verifying a transaction.
// Already heap-allocated inside `VerifyResult`, `Downloads::Item`, and `BoxError`.
#[derive(Debug, Clone)]
#[allow(dead_code, clippy::large_enum_variant)]
pub enum TransactionDownloadVerifyError {
    InState,

    StateError(CloneError),

    DownloadFailed(CloneError),

    Cancelled,

    Invalid {
        error: zebra_consensus::error::TransactionError,
        advertiser_addr: Option<PeerSocketAddr>,
        /// The transaction's consensus branch upgrade, if its version contains one.
        transaction_upgrade: Option<NetworkUpgrade>,
        /// The candidate block height used for mempool consensus verification.
        verification_height: Height,
        /// The best chain tip reported by the state before verification started.
        expected_tip: Option<(Height, block::Hash)>,
        /// The mempool's last seen chain tip hash when this task was queued, if provided.
        enqueued_tip_hash: Option<block::Hash>,
        /// Legacy and PQ outpoints spent by the transaction, populated on missing-input failures.
        spent_outpoints: Vec<transparent::OutPoint>,
    },

    NonStandard(NonStandardTransactionError),
}

impl std::fmt::Display for TransactionDownloadVerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InState => f.write_str("transaction is already in state"),
            Self::StateError(error) => write!(f, "error in state service: {error}"),
            Self::DownloadFailed(error) => write!(f, "error downloading transaction: {error}"),
            Self::Cancelled => f.write_str("transaction download / verification was cancelled"),
            Self::Invalid { error, .. } => {
                write!(f, "transaction did not pass consensus validation: {error}")
            }
            Self::NonStandard(error) => write!(f, "transaction is non-standard: {error}"),
        }
    }
}

impl std::error::Error for TransactionDownloadVerifyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InState | Self::NonStandard(_) => Some(&NonRetryableError),
            Self::StateError(error) | Self::DownloadFailed(error) => Some(error),
            Self::Cancelled => None,
            Self::Invalid { error, .. } => Some(error),
        }
    }
}

/// Wraps a [`TransactionDownloadVerifyError`] with its [`UnminedTxId`] for RPC responder channels,
/// preserving the typed [`Error::source`](std::error::Error::source) chain for retry filtering.
#[derive(Error, Debug)]
#[error("failed to validate tx: {tx_id}, error: {error}")]
struct FailedToValidateTxError {
    tx_id: UnminedTxId,
    #[source]
    error: TransactionDownloadVerifyError,
}

impl TransactionDownloadVerifyError {
    /// Returns a bounded metric label, excluding nested errors and transaction details.
    pub(super) fn metric_label(&self) -> &'static str {
        match self {
            Self::InState => "in_state",
            Self::StateError(_) => "state_error",
            Self::DownloadFailed(_) => "download_failed",
            Self::Cancelled => "cancelled",
            Self::Invalid { .. } => "invalid",
            Self::NonStandard(_) => "non_standard",
        }
    }
}

/// A download and verify result queued before notifying the mempool.
type VerifyResult = Result<
    Result<
        (
            VerifiedUnminedTx,
            Vec<transparent::OutPoint>,
            Option<Height>,
            Option<oneshot::Sender<Result<(), BoxError>>>,
        ),
        Box<(TransactionDownloadVerifyError, UnminedTxId)>,
    >,
    (UnminedTxId, tokio::time::error::Elapsed),
>;

/// Represents a [`Stream`] of download and verification tasks.
#[pin_project(PinnedDrop)]
#[derive(Debug)]
pub struct Downloads<ZN, ZV, ZS>
where
    ZN: Service<zn::Request, Response = zn::Response, Error = BoxError> + Send + Clone + 'static,
    ZN::Future: Send,
    ZV: Service<tx::MempoolRequest, Response = tx::MempoolResponse, Error = BoxError>
        + Send
        + Clone
        + 'static,
    ZV::Future: Send,
    ZS: Service<zs::Request, Response = zs::Response, Error = BoxError> + Send + Clone + 'static,
    ZS::Future: Send,
{
    // Services
    /// A service that forwards requests to connected peers, and returns their
    /// responses.
    network: ZN,

    /// A service that verifies downloaded transactions.
    verifier: ZV,

    /// A service that manages cached blockchain state.
    state: ZS,

    /// The maximum OP_RETURN script size for the standard output checks.
    max_datacarrier_bytes: u32,

    /// The shielded pools whose transactions are refused before verification.
    reject_shielded_pools: Vec<ShieldedPool>,

    // Internal downloads state
    /// Pending tasks, retained to reap finished tasks and propagate panics.
    #[pin]
    pending: FuturesUnordered<JoinHandle<()>>,

    /// The results of finished download and verify tasks.
    results: mpsc::UnboundedReceiver<VerifyResult>,

    /// The sender each task uses to queue its result.
    results_sender: mpsc::UnboundedSender<VerifyResult>,

    /// Transactions whose results have not been consumed, including cancelled tasks.
    in_flight: usize,

    /// A list of channels that can be used to cancel pending transaction
    /// download and verify tasks. Each entry also stores the corresponding
    /// gossip request and the announcing peer (when known), so completion can
    /// release the per-peer slot by `UnminedTxId` lookup.
    cancel_handles: HashMap<
        UnminedTxId,
        (
            oneshot::Sender<CancelDownloadAndVerify>,
            Gossip,
            Option<SocketAddr>,
        ),
    >,

    /// The number of currently in-flight download tasks per advertising host,
    /// keyed on the peer's [`IpAddr`].
    ///
    /// Keyed on the host IP rather than the full `SocketAddr` so that all
    /// connections from one host share a single budget: the `source` is a
    /// transient `(IP, ephemeral port)`, so per-`SocketAddr` keying would give
    /// each connection its own bucket. This matches the inbound-block download
    /// cap (`in_flight_ips`). See #10685.
    ///
    /// Invariant: an IP is present here with count `n` iff exactly `n` entries in
    /// [`Self::cancel_handles`] have a source with that IP. Enforces
    /// [`MAX_INBOUND_CONCURRENCY_PER_PEER`]. See `GHSA-4fc2-h7jh-287c`.
    pending_per_peer: HashMap<IpAddr, usize>,

    /// Wakes the queue checker to store and announce verified transactions.
    transaction_verified: Arc<Notify>,
}

impl<ZN, ZV, ZS> Stream for Downloads<ZN, ZV, ZS>
where
    ZN: Service<zn::Request, Response = zn::Response, Error = BoxError> + Send + Clone + 'static,
    ZN::Future: Send,
    ZV: Service<tx::MempoolRequest, Response = tx::MempoolResponse, Error = BoxError>
        + Send
        + Clone
        + 'static,
    ZV::Future: Send,
    ZS: Service<zs::Request, Response = zs::Response, Error = BoxError> + Send + Clone + 'static,
    ZS::Future: Send,
{
    type Item = Result<
        Result<
            (
                VerifiedUnminedTx,
                Vec<transparent::OutPoint>,
                Option<Height>,
                Option<oneshot::Sender<Result<(), BoxError>>>,
            ),
            Box<(UnminedTxId, TransactionDownloadVerifyError)>,
        >,
        (UnminedTxId, tokio::time::error::Elapsed),
    >;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Option<Self::Item>> {
        let mut this = self.project();

        // Results arrive separately; join handles still propagate task panics.
        while let Poll::Ready(Some(join_result)) = this.pending.as_mut().poll_next(cx) {
            join_result.expect("transaction download and verify tasks must not panic");
        }

        let result = this.results.poll_recv(cx);
        // A cooperative yield must not strand queued results: the mempool returns readiness
        // on Pending, so only another queue-check request will resume draining them.
        if result.is_pending() && !this.results.is_empty() {
            this.transaction_verified.notify_one();
        }
        let item = if let Some(result) = ready!(result) {
            *this.in_flight -= 1;
            let (result, completed_txid) = match result {
                Ok(Ok((tx, spent_mempool_outpoints, tip_height, rsp_tx))) => {
                    let hash = tx.transaction.id;
                    (
                        Ok(Ok((tx, spent_mempool_outpoints, tip_height, rsp_tx))),
                        Some(hash),
                    )
                }
                Ok(Err(boxed_err)) => {
                    let (e, hash) = *boxed_err;
                    (Ok(Err(Box::new((hash, e)))), Some(hash))
                }
                Err((txid, elapsed)) => {
                    // Treat a verification timeout as a terminal completion so the
                    // shared cleanup below removes the `cancel_handles` entry — the
                    // GHSA-65jj fix, which drops the resident `Gossip` (~2 MB per tx)
                    // so it can't leak until OOM — and releases the per-peer queue
                    // slot. A bare handle removal here left the slot pinned, so a
                    // peer that timed out `MAX_INBOUND_CONCURRENCY_PER_PEER`
                    // transactions could no longer queue any from that source.
                    // See #10684.
                    (Err((txid, elapsed)), Some(txid))
                }
            };

            if let Some(hash) = completed_txid {
                if let Some((_, _gossip, Some(source))) = this.cancel_handles.remove(&hash) {
                    Self::release_peer_slot(this.pending_per_peer, source);
                }
            }

            Some(result)
        } else {
            None
        };

        Poll::Ready(item)
    }
}

impl<ZN, ZV, ZS> Downloads<ZN, ZV, ZS>
where
    ZN: Service<zn::Request, Response = zn::Response, Error = BoxError> + Send + Clone + 'static,
    ZN::Future: Send,
    ZV: Service<tx::MempoolRequest, Response = tx::MempoolResponse, Error = BoxError>
        + Send
        + Clone
        + 'static,
    ZV::Future: Send,
    ZS: Service<zs::Request, Response = zs::Response, Error = BoxError> + Send + Clone + 'static,
    ZS::Future: Send,
{
    /// Initialize a new download stream with the provided services.
    ///
    /// `network` is used to download transactions.
    /// `verifier` is used to verify transactions.
    /// `state` is used to check if transactions are already in the state.
    ///
    /// The notification wakes the queue checker after each verified transaction is queued.
    ///
    /// The [`Downloads`] stream is agnostic to the network policy, so retry and
    /// timeout limits should be applied to the `network` service passed into
    /// this constructor.
    pub fn new(network: ZN, verifier: ZV, state: ZS, transaction_verified: Arc<Notify>) -> Self {
        let (results_sender, results) = mpsc::unbounded_channel();

        Self {
            network,
            verifier,
            state,
            max_datacarrier_bytes: DEFAULT_MAX_DATACARRIER_BYTES,
            reject_shielded_pools: Vec::new(),
            pending: FuturesUnordered::new(),
            results,
            results_sender,
            in_flight: 0,
            cancel_handles: HashMap::new(),
            pending_per_peer: HashMap::new(),
            transaction_verified,
        }
    }

    /// Sets the maximum OP_RETURN script size used by the standard output checks.
    pub fn with_max_datacarrier_bytes(mut self, max_datacarrier_bytes: u32) -> Self {
        self.max_datacarrier_bytes = max_datacarrier_bytes;
        self
    }

    /// Sets the shielded pools whose transactions are refused before verification.
    pub fn with_reject_shielded_pools(mut self, reject_shielded_pools: Vec<ShieldedPool>) -> Self {
        self.reject_shielded_pools = reject_shielded_pools;
        self
    }

    /// Queue a transaction for download (if needed) and verification.
    ///
    /// Returns the action taken in response to the queue request.
    ///
    /// When `source` is `Some`, the per-peer cap
    /// [`MAX_INBOUND_CONCURRENCY_PER_PEER`] is enforced; crawler-driven and
    /// locally-pushed transactions pass `None` and are not capped per peer.
    pub fn download_if_needed_and_verify(
        &mut self,
        gossiped_tx: Gossip,
        source: Option<SocketAddr>,
        rsp_tx: Option<oneshot::Sender<Result<(), BoxError>>>,
    ) -> Result<(), MempoolError> {
        self.download_if_needed_and_verify_with_tip(gossiped_tx, source, rsp_tx, None)
    }

    /// Queue a transaction for download (if needed) and verification, recording the mempool's
    /// `enqueued_tip_hash` so stale-tip verification errors are not cached after a tip advance.
    #[instrument(skip(self, gossiped_tx), fields(txid = %gossiped_tx.id()))]
    #[allow(clippy::unwrap_in_result)]
    pub(super) fn download_if_needed_and_verify_with_tip(
        &mut self,
        gossiped_tx: Gossip,
        source: Option<SocketAddr>,
        mut rsp_tx: Option<oneshot::Sender<Result<(), BoxError>>>,
        enqueued_tip_hash: Option<block::Hash>,
    ) -> Result<(), MempoolError> {
        let txid = gossiped_tx.id();

        if self.cancel_handles.contains_key(&txid) {
            debug!(
                ?txid,
                queue_len = self.in_flight,
                ?MAX_INBOUND_CONCURRENCY,
                "transaction id already queued for inbound download: ignored transaction"
            );
            metrics::gauge!("mempool.currently.queued.transactions",).set(self.in_flight as f64);

            return Err(MempoolError::AlreadyQueued);
        }

        if self.in_flight >= MAX_INBOUND_CONCURRENCY {
            debug!(
                ?txid,
                queue_len = self.in_flight,
                ?MAX_INBOUND_CONCURRENCY,
                "too many transactions queued for inbound download: ignored transaction"
            );
            metrics::gauge!("mempool.currently.queued.transactions",).set(self.in_flight as f64);

            return Err(MempoolError::FullQueue);
        }

        // Per-peer cap: a single advertising host (keyed by IP) cannot saturate
        // the queue with attacker-supplied fake txids. See `GHSA-4fc2-h7jh-287c`.
        if let Some(source) = source {
            let count = self
                .pending_per_peer
                .get(&source.ip())
                .copied()
                .unwrap_or(0);
            if count >= MAX_INBOUND_CONCURRENCY_PER_PEER {
                debug!(
                    ?txid,
                    peer_queue_len = count,
                    ?MAX_INBOUND_CONCURRENCY_PER_PEER,
                    "too many transactions queued for this peer: ignored transaction"
                );
                metrics::counter!("mempool.full_queue.per_peer.total").increment(1);
                return Err(MempoolError::FullQueue);
            }
        }

        // This oneshot is used to signal cancellation to the download task.
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<CancelDownloadAndVerify>();

        let network = self.network.clone();
        let verifier = self.verifier.clone();
        let mut state = self.state.clone();
        let max_datacarrier_bytes = self.max_datacarrier_bytes;
        let reject_shielded_pools = self.reject_shielded_pools.clone();
        let pushed_advertiser_addr = source.map(PeerSocketAddr::from);

        let gossiped_tx_req = gossiped_tx.clone();

        let fut = async move {
            // Don't download/verify if the transaction is already in the best chain.
            Self::transaction_in_best_chain(&mut state, txid).await?;

            trace!(?txid, "transaction is not in best chain");

            let (expected_tip, next_height) = match state.oneshot(zs::Request::Tip).await {
                Ok(zs::Response::Tip(None)) => Ok((None, Height(0))),
                Ok(zs::Response::Tip(Some((height, hash)))) => {
                    let next_height =
                        (height + 1).expect("valid heights are far below the maximum");
                    Ok((Some((height, hash)), next_height))
                }
                Ok(_) => unreachable!("wrong response"),
                Err(e) => Err(TransactionDownloadVerifyError::StateError(e.into())),
            }?;
            let tip_height = expected_tip.map(|(height, _)| height);

            trace!(?txid, ?next_height, "got next height");

            let (tx, advertiser_addr) = match gossiped_tx {
                Gossip::Id(txid) => {
                    let req = zn::Request::TransactionsById(std::iter::once(txid).collect());

                    let tx = match network
                        .oneshot(req)
                        .await
                        .map_err(CloneError::from)
                        .map_err(TransactionDownloadVerifyError::DownloadFailed)?
                    {
                        zn::Response::Transactions(mut txs) => txs.pop().ok_or_else(|| {
                            TransactionDownloadVerifyError::DownloadFailed(
                                BoxError::from("no transactions returned").into(),
                            )
                        })?,
                        _ => unreachable!("wrong response to transaction request"),
                    };

                    let (tx, advertiser_addr) = tx.available().expect(
                        "unexpected missing tx status: single tx failures should be errors",
                    );

                    metrics::counter!(
                        "mempool.downloaded.transactions.total",
                        "version" => format!("{}",tx.transaction.version()),
                    ).increment(1);
                    (tx, advertiser_addr)
                }
                Gossip::Tx(tx) => {
                    metrics::counter!(
                        "mempool.pushed.transactions.total",
                        "version" => format!("{}",tx.transaction.version()),
                    ).increment(1);
                    (tx, pushed_advertiser_addr)
                }
            };

            trace!(?txid, "got tx");

            // Node policy, checked only here: every transaction enters the mempool in this task.
            if let Some(&pool) = reject_shielded_pools.iter().find(|pool| match pool {
                ShieldedPool::Sapling => tx.transaction.has_sapling_shielded_data(),
                ShieldedPool::Orchard => tx.transaction.has_orchard_shielded_data(),
                ShieldedPool::Ironwood => tx.transaction.has_ironwood_shielded_data(),
            }) {
                return Err(TransactionDownloadVerifyError::NonStandard(
                    NonStandardTransactionError::RejectedShieldedPool(pool),
                ));
            }

            // Reject non-standard outputs before verifying scripts and proofs, like zcashd.
            check_standard_outputs(&tx.transaction, max_datacarrier_bytes)
                .map_err(TransactionDownloadVerifyError::NonStandard)?;

            let transaction_upgrade = tx.transaction.network_upgrade();
            let result = verifier
                .oneshot(tx::MempoolRequest {
                    transaction: tx.clone(),
                    height: next_height,
                })
                .map_ok(|rsp| {
                    let tx::MempoolResponse { transaction, spent_mempool_outpoints } = rsp;

                    (transaction, spent_mempool_outpoints, tip_height)
                })
                .await;

            // Hide the transaction data to avoid filling the logs
            trace!(?txid, result = ?result.as_ref().map(|_tx| ()), "verified transaction for the mempool");

            result.map_err(|error| {
                let error: zebra_consensus::error::TransactionError = error.into();
                let spent_outpoints = matches!(
                    error,
                    zebra_consensus::error::TransactionError::TransparentInputNotFound
                )
                .then(|| tx.transaction.spent_outpoints().collect())
                .unwrap_or_default();

                TransactionDownloadVerifyError::Invalid {
                    error,
                    advertiser_addr,
                    transaction_upgrade,
                    verification_height: next_height,
                    expected_tip,
                    enqueued_tip_hash,
                    spent_outpoints,
                }
            })
        }
        .map_ok(|(tx, spent_mempool_outpoints, tip_height)| {
            metrics::counter!(
                "mempool.verified.transactions.total",
                "version" => format!("{}", tx.transaction.transaction.version()),
            ).increment(1);
            (tx, spent_mempool_outpoints, tip_height)
        })
        // Tack the hash onto the error so we can remove the cancel handle
        // on failure as well as on success.
        .map_err(move |e| Box::new((e, txid)))
        .inspect(move |result| {
            // Hide the transaction data to avoid filling the logs
            let result = result.as_ref().map(|_tx| txid);
            debug!("mempool transaction result: {result:?}");
        })
        .in_current_span();

        let transaction_verified = self.transaction_verified.clone();
        let results_sender = self.results_sender.clone();
        let task = tokio::spawn(async move {
            let fut = tokio::time::timeout(RATE_LIMIT_DELAY, fut);
            let mut pending_err_rsp: Option<(oneshot::Sender<Result<(), BoxError>>, BoxError)> =
                None;

            // Prefer the cancel handle if both are ready.
            let result = tokio::select! {
                biased;
                _ = &mut cancel_rx => {
                    trace!("task cancelled prior to completion");
                    metrics::counter!("mempool.cancelled.verify.tasks.total").increment(1);
                    if let Some(rsp_tx) = rsp_tx.take() {
                        pending_err_rsp = Some((rsp_tx, "verification cancelled".into()));
                    }

                    Ok(Err(Box::new((TransactionDownloadVerifyError::Cancelled, txid))))
                }
                verification = fut => {
                    verification
                        .inspect_err(|_elapsed| {
                            if let Some(rsp_tx) = rsp_tx.take() {
                                pending_err_rsp = Some((
                                    rsp_tx,
                                    "timeout waiting for verification result".into(),
                                ));
                            }
                        })
                        .map_err(|elapsed| (txid, elapsed))
                        .map(|inner_result| {
                            match inner_result {
                                Ok((transaction, spent_mempool_outpoints, tip_height)) => Ok((transaction, spent_mempool_outpoints, tip_height, rsp_tx)),
                                Err(boxed_err) => {
                                    let (tx_verifier_error, tx_id) = *boxed_err;
                                    if let Some(rsp_tx) = rsp_tx.take() {
                                        let error = FailedToValidateTxError {
                                            tx_id,
                                            error: tx_verifier_error.clone(),
                                        };
                                        pending_err_rsp = Some((rsp_tx, error.into()));
                                    };

                                    Err(Box::new((tx_verifier_error, tx_id)))
                                }
                            }
                        })
                },
            };

            // Queue before notifying or answering `rsp_tx`: the woken mempool or retrying caller
            // must see the result in `results` (so `poll_ready` drains it and releases
            // `cancel_handles`) even if this task has not exited yet. A dropped downloader needs
            // no notification.
            //
            // Only a verified transaction can be stored and announced. Failures wait for the next
            // mempool request or the queue checker's backstop, so each one doesn't trigger its own
            // queue check and mempool change.
            let is_verified = matches!(result, Ok(Ok(_)));
            if results_sender.send(result).is_ok() && is_verified {
                transaction_verified.notify_one();
            }
            if let Some((rsp_tx, err)) = pending_err_rsp {
                let _ = rsp_tx.send(Err(err));
            }
        });

        self.pending.push(task);
        self.in_flight += 1;
        assert!(
            self.cancel_handles
                .insert(txid, (cancel_tx, gossiped_tx_req, source))
                .is_none(),
            "transactions are only queued once"
        );
        if let Some(source) = source {
            // The per-peer cap check above ensures this can't exceed
            // `MAX_INBOUND_CONCURRENCY_PER_PEER`.
            *self.pending_per_peer.entry(source.ip()).or_insert(0) += 1;
        }

        debug!(
            ?txid,
            queue_len = self.in_flight,
            ?MAX_INBOUND_CONCURRENCY,
            "queued transaction hash for download"
        );
        metrics::gauge!("mempool.currently.queued.transactions",).set(self.in_flight as f64);
        metrics::counter!("mempool.queued.transactions.total").increment(1);

        Ok(())
    }

    /// Cancel download/verification tasks of transactions with the
    /// given transaction hash (see [`UnminedTxId::mined_id`]).
    pub fn cancel(&mut self, mined_ids: &HashSet<transaction::Hash>) {
        // TODO: this can be simplified with [`HashMap::drain_filter`] which
        // is currently nightly-only experimental API.
        let removed_txids: Vec<UnminedTxId> = self
            .cancel_handles
            .keys()
            .filter(|txid| mined_ids.contains(&txid.mined_id()))
            .cloned()
            .collect();

        for txid in removed_txids {
            if let Some((cancel_tx, _gossip, source)) = self.cancel_handles.remove(&txid) {
                let _ = cancel_tx.send(CancelDownloadAndVerify);
                if let Some(source) = source {
                    Self::release_peer_slot(&mut self.pending_per_peer, source);
                }
            }
        }
    }

    /// Cancel all running tasks. Their admission slots remain reserved until results are consumed.
    // Note: copied from zebrad/src/components/sync/downloads.rs
    pub fn cancel_all(&mut self) {
        // Replace the pending task list with an empty one and drop it.
        let _ = std::mem::take(&mut self.pending);
        // Signal cancellation to all running tasks.
        // Since we already dropped the JoinHandles above, they should
        // fail silently.
        for (_hash, (cancel_tx, _gossip, _source)) in self.cancel_handles.drain() {
            let _ = cancel_tx.send(CancelDownloadAndVerify);
        }
        self.pending_per_peer.clear();
        assert!(self.pending.is_empty());
        assert!(self.cancel_handles.is_empty());
        metrics::gauge!("mempool.currently.queued.transactions",).set(self.in_flight as f64);
    }

    /// Decrement the per-host pending count for `source`'s IP, removing the entry
    /// when it reaches zero.
    fn release_peer_slot(pending_per_peer: &mut HashMap<IpAddr, usize>, source: SocketAddr) {
        let ip = source.ip();
        if let Some(count) = pending_per_peer.get_mut(&ip) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                pending_per_peer.remove(&ip);
            }
        }
    }

    /// Get the number of transactions whose results have not been consumed.
    #[allow(dead_code)]
    pub fn in_flight(&self) -> usize {
        self.in_flight
    }

    /// Get a list of the currently pending transaction requests.
    pub fn transaction_requests(&self) -> impl Iterator<Item = &Gossip> {
        self.cancel_handles
            .iter()
            .map(|(_tx_id, (_handle, tx, _source))| tx)
    }

    /// Check if transaction is already in the best chain.
    async fn transaction_in_best_chain(
        state: &mut ZS,
        txid: UnminedTxId,
    ) -> Result<(), TransactionDownloadVerifyError> {
        match state
            .ready()
            .await
            .map_err(CloneError::from)
            .map_err(TransactionDownloadVerifyError::StateError)?
            .call(zs::Request::Transaction(txid.mined_id()))
            .await
        {
            Ok(zs::Response::Transaction(None)) => Ok(()),
            Ok(zs::Response::Transaction(Some(_))) => Err(TransactionDownloadVerifyError::InState),
            Ok(_) => unreachable!("wrong response"),
            Err(e) => Err(TransactionDownloadVerifyError::StateError(e.into())),
        }?;

        Ok(())
    }
}

#[pinned_drop]
impl<ZN, ZV, ZS> PinnedDrop for Downloads<ZN, ZV, ZS>
where
    ZN: Service<zn::Request, Response = zn::Response, Error = BoxError> + Send + Clone + 'static,
    ZN::Future: Send,
    ZV: Service<tx::MempoolRequest, Response = tx::MempoolResponse, Error = BoxError>
        + Send
        + Clone
        + 'static,
    ZV::Future: Send,
    ZS: Service<zs::Request, Response = zs::Response, Error = BoxError> + Send + Clone + 'static,
    ZS::Future: Send,
{
    fn drop(mut self: Pin<&mut Self>) {
        self.cancel_all();

        metrics::gauge!("mempool.currently.queued.transactions").set(0 as f64);
    }
}

#[cfg(test)]
mod tests;
