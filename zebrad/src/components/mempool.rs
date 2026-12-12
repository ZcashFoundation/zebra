//! Zebra mempool.
//!
//! A zebrad application component that manages the active collection, reception,
//! gossip, verification, in-memory storage, eviction, and rejection of unmined Zcash
//! transactions (those that have not been confirmed in a mined block on the
//! blockchain).
//!
//! Major parts of the mempool include:
//!  * [Mempool Service][`Mempool`]
//!    * activates when the syncer is near the chain tip
//!    * spawns [download and verify tasks][`downloads::Downloads`] for each crawled or gossiped transaction
//!    * handles in-memory [storage][`storage::Storage`] of unmined transactions
//!  * [Crawler][`crawler::Crawler`]
//!    * runs in the background to periodically poll peers for fresh unmined transactions
//!  * [Queue Checker][`queue_checker::QueueChecker`]
//!    * runs in the background, polling the mempool to store newly verified transactions
//!  * [Transaction Gossip Task][`gossip::gossip_mempool_transaction_id`]
//!    * runs in the background and gossips newly added mempool transactions
//!      to peers

use std::{
    collections::HashSet,
    future::Future,
    iter,
    ops::Bound,
    pin::{pin, Pin},
    sync::Arc,
    task::{Context, Poll},
};

use chrono::{DateTime, Duration, Utc};
use futures::{future::FutureExt, stream::Stream};
use tokio::sync::{broadcast, mpsc, oneshot, Notify};
use tower::{buffer::Buffer, timeout::Timeout, util::BoxService, Service};

use zebra_chain::{
    block::{self, Height},
    chain_sync_status::ChainSyncStatus,
    chain_tip::ChainTip,
    parameters::{Network, NetworkUpgrade},
    serialization::TrustedPreallocate,
    transaction::{Transaction, UnminedTxId},
};
use zebra_consensus::{error::TransactionError, transaction};
use zebra_network as zn;
use zebra_node_services::mempool::{
    CreatedOrSpent, Gossip, MempoolChange, MempoolTxSubscriber, Request, Response,
};
use zebra_state as zs;
use zebra_state::{ChainTipChange, TipAction};

use crate::components::sync::SyncStatus;

pub mod config;
mod crawler;
pub mod downloads;
mod error;
pub mod gossip;
mod pending_outputs;
mod queue_checker;
mod storage;

#[cfg(test)]
mod tests;

pub use crate::BoxError;

pub use config::Config;
pub use crawler::Crawler;
pub use error::MempoolError;
pub use gossip::gossip_mempool_transaction_id;
pub use queue_checker::QueueChecker;
pub use storage::{
    ExactTipRejectionError, SameEffectsChainRejectionError, SameEffectsTipRejectionError, Storage,
};

#[cfg(test)]
pub use self::tests::UnboxMempoolError;

use downloads::{
    Downloads as TxDownloads, TransactionDownloadVerifyError, TRANSACTION_DOWNLOAD_TIMEOUT,
    TRANSACTION_VERIFY_TIMEOUT,
};

type Outbound = Buffer<BoxService<zn::Request, zn::Response, zn::BoxError>, zn::Request>;
type State = Buffer<BoxService<zs::Request, zs::Response, zs::BoxError>, zs::Request>;
type TxVerifier = Buffer<
    BoxService<transaction::MempoolRequest, transaction::MempoolResponse, TransactionError>,
    transaction::MempoolRequest,
>;
type InboundTxDownloads = TxDownloads<Timeout<Outbound>, Timeout<TxVerifier>, State>;

/// The wall-clock window around a network upgrade activation where an adjacent upgrade's branch ID
/// receives no peer score: 40 blocks at 75 seconds, 120 blocks at ZIP 218's 25 seconds.
const BRANCH_ID_GRACE_PERIOD: Duration = Duration::minutes(50);

/// The oldest best tip at which the mempool can start on Mainnet.
///
/// Short sync batches don't show that Zebra is near the network tip, because a node with few
/// useful peers also gets short batches. This matches the tip age limit `getblocktemplate`
/// applies on Mainnet, so the mempool is active whenever the RPC builds templates.
const MAX_START_TIP_AGE: Duration = Duration::seconds(7_500);

/// Returns `true` if the best tip is recent enough to start the mempool on `network` at `now`.
///
/// Test networks accept any tip age, as `getblocktemplate` does, so miners can restart a
/// network that has stalled for longer than [`MAX_START_TIP_AGE`].
fn is_near_network_tip(
    network: &Network,
    latest_chain_tip: &impl ChainTip,
    now: DateTime<Utc>,
) -> bool {
    !matches!(network, Network::Mainnet)
        || latest_chain_tip
            .best_tip_block_time()
            .is_some_and(|block_time| now - block_time <= MAX_START_TIP_AGE)
}

/// Returns the mempool peer score after applying branch ID activation policy.
fn adjusted_mempool_misbehavior_score(
    error: &TransactionError,
    transaction_upgrade: Option<NetworkUpgrade>,
    verification_height: Height,
    network: &Network,
) -> u32 {
    let is_grace_mismatch =
        match (error, transaction_upgrade) {
            (TransactionError::WrongConsensusBranchId, Some(_)) => true,
            // V4 and older transactions commit to the branch ID only in their signatures, so one
            // signed for an adjacent upgrade fails its scripts instead. zcashd checks the previous
            // branch ID explicitly; Zebra doesn't, so it forgives any script failure in the window.
            (TransactionError::Script(_), None) => true,
            _ => false,
        } && is_in_branch_id_grace_period(transaction_upgrade, verification_height, network);

    // A branch ID for an upgrade after ours is valid on a chain that is ahead of ours, for example
    // while this node is still syncing, or where another node sets a height that this release
    // doesn't have yet, so a peer can honestly relay it.
    let is_future_branch_id = matches!(error, TransactionError::WrongConsensusBranchId)
        && transaction_upgrade.is_some_and(|transaction_upgrade| {
            transaction_upgrade.activation_height(network).map_or(
                transaction_upgrade > NetworkUpgrade::current(network, verification_height),
                |activation_height| activation_height > verification_height,
            )
        });

    // Lock times are checked against our own tip, so a peer whose tip is ahead can honestly
    // relay a transaction we reject.
    let is_tip_relative_lock_time = matches!(
        error,
        TransactionError::LockedUntilAfterBlockHeight(_)
            | TransactionError::LockedUntilAfterBlockTime(_)
    );

    // A v4 transaction can't be valid from NU7, and its version error isn't scored, because a peer
    // that hasn't reached NU7 can relay one honestly. The ZIP 219 balance rule only applies from
    // NU8, but it runs before the version check, so it rejects a v4 Sapling deposit first. Only v4
    // transactions have a Sapling bundle and no branch ID.
    let is_v4_sapling_deposit = matches!(error, TransactionError::NegativeSaplingValueBalance)
        && transaction_upgrade.is_none();

    if is_grace_mismatch
        || is_future_branch_id
        || is_tip_relative_lock_time
        || is_v4_sapling_deposit
    {
        0
    } else {
        error.mempool_misbehavior_score()
    }
}

/// Returns `true` if `transaction_upgrade` activates immediately before or after the upgrade
/// current at `height` on `network`, and `height` is within the grace window of that boundary.
/// `None` matches either adjacent upgrade.
fn is_in_branch_id_grace_period(
    transaction_upgrade: Option<NetworkUpgrade>,
    height: Height,
    network: &Network,
) -> bool {
    let activations = network.activation_list();
    let Some((&current_height, &current)) = activations.range(..=height).next_back() else {
        return false;
    };
    let grace_blocks =
        BRANCH_ID_GRACE_PERIOD.num_seconds() / current.target_spacing().num_seconds();
    let matches = |upgrade| transaction_upgrade.is_none_or(|tx_upgrade| tx_upgrade == upgrade);

    let previous = activations.range(..current_height).next_back();
    let next = activations
        .range((Bound::Excluded(height), Bound::Unbounded))
        .next();

    previous
        .is_some_and(|(_, &previous)| matches(previous) && height - current_height < grace_blocks)
        || next.is_some_and(|(&next_height, &next)| {
            matches(next) && next_height - height <= grace_blocks
        })
}

/// The state of the mempool.
///
/// Indicates whether it is enabled or disabled and, if enabled, contains
/// the necessary data to run it.
//
// Zebra only has one mempool, so the enum variant size difference doesn't matter.
#[allow(clippy::large_enum_variant)]
#[derive(Default)]
enum ActiveState {
    /// The Mempool is disabled.
    #[default]
    Disabled,

    /// The Mempool is enabled.
    Enabled {
        /// The Mempool storage itself.
        ///
        /// # Correctness
        ///
        /// Only components internal to the [`Mempool`] struct are allowed to
        /// inject transactions into `storage`, as transactions must be verified beforehand.
        storage: Storage,

        /// The transaction download and verify stream.
        tx_downloads: Pin<Box<InboundTxDownloads>>,

        /// Last seen chain tip hash that mempool transactions have been verified against.
        ///
        /// In some tests, this is initialized to the latest chain tip, then updated in `poll_ready()` before each request.
        last_seen_tip_hash: block::Hash,
    },
}

impl ActiveState {
    /// Returns the current state, leaving [`Self::Disabled`] in its place.
    fn take(&mut self) -> Self {
        std::mem::take(self)
    }

    /// Returns a list of requests that will retry every stored and pending transaction.
    fn transaction_retry_requests(&self) -> Vec<Gossip> {
        match self {
            ActiveState::Disabled => Vec::new(),
            ActiveState::Enabled {
                storage,
                tx_downloads,
                ..
            } => {
                let mut transactions = Vec::new();

                let storage = storage
                    .transactions()
                    .values()
                    .map(|tx| tx.transaction.clone().into());
                transactions.extend(storage);

                let pending = tx_downloads.transaction_requests().cloned();
                transactions.extend(pending);

                transactions
            }
        }
    }

    /// Returns the number of pending transactions waiting for download or verify,
    /// or zero if the mempool is disabled.
    #[cfg(feature = "progress-bar")]
    fn queued_transaction_count(&self) -> usize {
        match self {
            ActiveState::Disabled => 0,
            ActiveState::Enabled { tx_downloads, .. } => tx_downloads.in_flight(),
        }
    }

    /// Returns the number of transactions in storage, or zero if the mempool is disabled.
    #[cfg(feature = "progress-bar")]
    fn transaction_count(&self) -> usize {
        match self {
            ActiveState::Disabled => 0,
            ActiveState::Enabled { storage, .. } => storage.transaction_count(),
        }
    }

    /// Returns the cost of the transactions in the mempool, according to ZIP-401.
    /// Returns zero if the mempool is disabled.
    #[cfg(feature = "progress-bar")]
    fn total_cost(&self) -> u64 {
        match self {
            ActiveState::Disabled => 0,
            ActiveState::Enabled { storage, .. } => storage.total_cost(),
        }
    }

    /// Returns the total serialized size of the verified transactions in the set,
    /// or zero if the mempool is disabled.
    ///
    /// See [`Storage::total_serialized_size()`] for details.
    #[cfg(feature = "progress-bar")]
    pub fn total_serialized_size(&self) -> usize {
        match self {
            ActiveState::Disabled => 0,
            ActiveState::Enabled { storage, .. } => storage.total_serialized_size(),
        }
    }

    /// Returns the number of rejected transaction hashes in storage,
    /// or zero if the mempool is disabled.
    #[cfg(feature = "progress-bar")]
    fn rejected_transaction_count(&mut self) -> usize {
        match self {
            ActiveState::Disabled => 0,
            ActiveState::Enabled { storage, .. } => storage.rejected_transaction_count(),
        }
    }
}

/// Mempool async management and query service.
///
/// The mempool is the set of all verified transactions that this node is aware
/// of that have yet to be confirmed by the Zcash network. A transaction is
/// confirmed when it has been included in a block ('mined').
pub struct Mempool {
    /// The configured Zcash network.
    network: Network,

    /// The configurable options for the mempool, persisted between states.
    config: Config,

    /// The state of the mempool.
    active_state: ActiveState,

    /// Allows checking if we are near the tip to enable/disable the mempool.
    sync_status: SyncStatus,

    /// Lets tests whose best tip is an old Mainnet block start the mempool on sync status alone.
    #[cfg(test)]
    skip_tip_age_check: bool,

    /// If the state's best chain tip has reached this height, always enable the mempool.
    debug_enable_at_height: Option<Height>,

    /// Allows efficient access to the best tip of the blockchain.
    latest_chain_tip: zs::LatestChainTip,

    /// Allows the detection of newly added chain tip blocks,
    /// and chain tip resets.
    chain_tip_change: ChainTipChange,

    /// Handle to the outbound service.
    /// Used to construct the transaction downloader.
    outbound: Outbound,

    /// Handle to the state service.
    /// Used to construct the transaction downloader.
    state: State,

    /// Handle to the transaction verifier service.
    /// Used to construct the transaction downloader.
    tx_verifier: TxVerifier,

    /// Sender part of a gossip transactions channel.
    /// Used to broadcast transaction ids to peers.
    transaction_sender: broadcast::Sender<MempoolChange>,

    /// Sender for reporting peer addresses that advertised unexpectedly invalid transactions.
    misbehavior_sender: mpsc::Sender<zn::MisbehaviorReport>,

    // Diagnostics
    //
    /// Queued transactions pending download or verification transmitter.
    /// Only displayed after the mempool's first activation.
    #[cfg(feature = "progress-bar")]
    queued_count_bar: Option<howudoin::Tx>,

    /// Number of mempool transactions transmitter.
    /// Only displayed after the mempool's first activation.
    #[cfg(feature = "progress-bar")]
    transaction_count_bar: Option<howudoin::Tx>,

    /// Mempool transaction cost transmitter.
    /// Only displayed after the mempool's first activation.
    #[cfg(feature = "progress-bar")]
    transaction_cost_bar: Option<howudoin::Tx>,

    /// Rejected transactions transmitter.
    /// Only displayed after the mempool's first activation.
    #[cfg(feature = "progress-bar")]
    rejected_count_bar: Option<howudoin::Tx>,

    /// Wakes the queue checker to store and announce verified transactions.
    transaction_verified: Arc<Notify>,
}

impl Mempool {
    /// Builds the mempool using a non-owning outbound network handle.
    ///
    /// Pass [`zn::NetworkService::background_service`] because the network's inbound handler
    /// retains the mempool and must not keep its own network alive.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        network: &Network,
        config: &Config,
        outbound: Outbound,
        state: State,
        tx_verifier: TxVerifier,
        sync_status: SyncStatus,
        latest_chain_tip: zs::LatestChainTip,
        chain_tip_change: ChainTipChange,
        misbehavior_sender: mpsc::Sender<zn::MisbehaviorReport>,
    ) -> (Self, MempoolTxSubscriber, Arc<Notify>) {
        let (transaction_sender, _) = tokio::sync::broadcast::channel(gossip::CHANNEL_CAPACITY);
        let transaction_subscriber = MempoolTxSubscriber::new(transaction_sender.clone());
        let transaction_verified = Arc::new(Notify::new());

        let mut service = Mempool {
            network: network.clone(),
            config: config.clone(),
            active_state: ActiveState::Disabled,
            sync_status,
            #[cfg(test)]
            skip_tip_age_check: false,
            debug_enable_at_height: config.debug_enable_at_height.map(Height),
            latest_chain_tip,
            chain_tip_change,
            outbound,
            state,
            tx_verifier,
            transaction_sender,
            misbehavior_sender,
            transaction_verified: transaction_verified.clone(),
            #[cfg(feature = "progress-bar")]
            queued_count_bar: None,
            #[cfg(feature = "progress-bar")]
            transaction_count_bar: None,
            #[cfg(feature = "progress-bar")]
            transaction_cost_bar: None,
            #[cfg(feature = "progress-bar")]
            rejected_count_bar: None,
        };

        // Make sure `is_enabled` is accurate.
        // Otherwise, it is only updated in `poll_ready`, right before each service call.
        let is_caught_up_to_start = service.is_caught_up_to_start();
        service.update_state(None, is_caught_up_to_start);

        (service, transaction_subscriber, transaction_verified)
    }

    /// Is the mempool enabled by a debug config option?
    fn is_enabled_by_debug(&self) -> bool {
        let mut is_debug_enabled = false;

        // optimise non-debug performance
        if self.debug_enable_at_height.is_none() {
            return is_debug_enabled;
        }

        let enable_at_height = self
            .debug_enable_at_height
            .expect("unexpected debug_enable_at_height: just checked for None");

        if let Some(best_tip_height) = self.latest_chain_tip.best_tip_height() {
            is_debug_enabled = best_tip_height >= enable_at_height;

            if is_debug_enabled && !self.is_enabled() {
                info!(
                    ?best_tip_height,
                    ?enable_at_height,
                    "enabling mempool for debugging"
                );
            }
        }

        is_debug_enabled
    }

    /// Returns `true` if Zebra is caught up enough to start the mempool.
    fn is_caught_up_to_start(&self) -> bool {
        #[cfg(test)]
        let skip_tip_age_check = self.skip_tip_age_check;
        #[cfg(not(test))]
        let skip_tip_age_check = false;

        let is_near_tip = self.sync_status.is_close_to_tip()
            && (skip_tip_age_check
                || is_near_network_tip(&self.network, &self.latest_chain_tip, Utc::now()));

        is_near_tip || self.is_enabled_by_debug()
    }

    /// Replaces the active state with a freshly-initialised [`ActiveState::Enabled`],
    /// using `tip_action`'s best tip hash as the `last_seen_tip_hash`.
    fn enable_at_tip(&mut self, tip_action: &TipAction) {
        let (last_seen_tip_hash, _) = tip_action.best_tip_hash_and_height();

        let tx_downloads = Box::pin(
            TxDownloads::new(
                Timeout::new(self.outbound.clone(), TRANSACTION_DOWNLOAD_TIMEOUT),
                Timeout::new(self.tx_verifier.clone(), TRANSACTION_VERIFY_TIMEOUT),
                self.state.clone(),
                self.transaction_verified.clone(),
            )
            .with_max_datacarrier_bytes(
                self.config
                    .max_datacarrier_bytes
                    .unwrap_or(config::DEFAULT_MAX_DATACARRIER_BYTES),
            )
            .with_reject_shielded_pools(self.config.reject_shielded_pools.clone()),
        );
        self.active_state = ActiveState::Enabled {
            storage: storage::Storage::new(&self.config),
            tx_downloads,
            last_seen_tip_hash,
        };
    }

    /// Activate the mempool once Zebra is close enough to the tip.
    ///
    /// Sync status only gates initial activation. Once the mempool is active,
    /// this method does not disable it.
    ///
    /// Accepts an optional [`TipAction`] for setting the `last_seen_tip_hash`
    /// field when enabling the mempool state. It will not enable the mempool if
    /// this is [`None`]. `is_caught_up_to_start` is supplied by the caller, which
    /// already computes it, to avoid evaluating the sync-status predicate twice.
    ///
    /// Returns `true` if the state changed.
    fn update_state(
        &mut self,
        tip_action: Option<&TipAction>,
        is_caught_up_to_start: bool,
    ) -> bool {
        // TODO: revisit these state transitions when sync status can prove
        // whether Zebra is behind the network tip.
        match (is_caught_up_to_start, self.is_enabled(), tip_action) {
            // the active state is up to date, or there is no tip action to activate the mempool
            (false, false, _) | (true, true, _) | (true, false, None) => return false,

            // Enable state - there should be a chain tip when Zebra is close to the network tip
            (true, false, Some(tip_action)) => {
                info!(
                    tip_height = ?tip_action.best_tip_height(),
                    "activating mempool: Zebra is close to the tip"
                );

                self.enable_at_tip(tip_action);
            }

            // TODO: only disable an already-active mempool when validated sync
            // state proves Zebra is behind a higher-work chain that follows
            // this node's consensus rules.
            //
            // The sync status can be triggered by lower-work forks,
            // stale peers, or peers on incompatible consensus rules, so
            // it is strong enough to delay initial activation but not to shut
            // down a working mempool.
            (false, true, _) => {
                return false;
            }
        };

        true
    }

    /// Return whether the mempool is enabled or not.
    pub fn is_enabled(&self) -> bool {
        match self.active_state {
            ActiveState::Disabled => false,
            ActiveState::Enabled { .. } => true,
        }
    }

    /// Remove expired transaction ids from a given list of inserted ones.
    fn remove_expired_from_peer_list(
        send_to_peers_ids: &HashSet<UnminedTxId>,
        expired_transactions: &HashSet<UnminedTxId>,
    ) -> HashSet<UnminedTxId> {
        send_to_peers_ids
            .iter()
            .filter(|id| !expired_transactions.contains(id))
            .copied()
            .collect()
    }

    /// Update metrics for the mempool.
    fn update_metrics(&mut self) {
        // Shutdown if needed
        #[cfg(feature = "progress-bar")]
        if matches!(howudoin::cancelled(), Some(true)) {
            self.disable_metrics();
            return;
        }

        // Initialize if just activated
        #[cfg(feature = "progress-bar")]
        if self.is_enabled()
            && (self.queued_count_bar.is_none()
                || self.transaction_count_bar.is_none()
                || self.transaction_cost_bar.is_none()
                || self.rejected_count_bar.is_none())
        {
            let _max_transaction_count = self.config.tx_cost_limit
                / zebra_chain::transaction::MEMPOOL_TRANSACTION_COST_THRESHOLD;

            let transaction_count_bar = *howudoin::new_root()
                .label("Mempool Transactions")
                .set_pos(0u64);
            // .set_len(max_transaction_count);

            let transaction_cost_bar = howudoin::new_with_parent(transaction_count_bar.id())
                .label("Mempool Cost")
                .set_pos(0u64)
                // .set_len(self.config.tx_cost_limit)
                .fmt_as_bytes(true);

            let queued_count_bar = *howudoin::new_with_parent(transaction_cost_bar.id())
                .label("Mempool Queue")
                .set_pos(0u64);
            // .set_len(
            //     u64::try_from(downloads::MAX_INBOUND_CONCURRENCY).expect("fits in u64"),
            // );

            let rejected_count_bar = *howudoin::new_with_parent(queued_count_bar.id())
                .label("Mempool Rejects")
                .set_pos(0u64);
            // .set_len(
            //     u64::try_from(storage::MAX_EVICTION_MEMORY_ENTRIES).expect("fits in u64"),
            // );

            self.transaction_count_bar = Some(transaction_count_bar);
            self.transaction_cost_bar = Some(transaction_cost_bar);
            self.queued_count_bar = Some(queued_count_bar);
            self.rejected_count_bar = Some(rejected_count_bar);
        }

        // Update if the mempool has ever been active
        #[cfg(feature = "progress-bar")]
        if let (
            Some(queued_count_bar),
            Some(transaction_count_bar),
            Some(transaction_cost_bar),
            Some(rejected_count_bar),
        ) = (
            self.queued_count_bar,
            self.transaction_count_bar,
            self.transaction_cost_bar,
            self.rejected_count_bar,
        ) {
            let queued_count = self.active_state.queued_transaction_count();
            let transaction_count = self.active_state.transaction_count();

            let transaction_cost = self.active_state.total_cost();
            let transaction_size = self.active_state.total_serialized_size();
            let transaction_size =
                indicatif::HumanBytes(transaction_size.try_into().expect("fits in u64"));

            let rejected_count = self.active_state.rejected_transaction_count();

            queued_count_bar.set_pos(u64::try_from(queued_count).expect("fits in u64"));

            transaction_count_bar.set_pos(u64::try_from(transaction_count).expect("fits in u64"));

            // Display the cost and cost limit, with the actual size as a description.
            //
            // Costs can be much higher than the transaction size due to the
            // MEMPOOL_TRANSACTION_COST_THRESHOLD minimum cost.
            transaction_cost_bar
                .set_pos(transaction_cost)
                .desc(format!("Actual size {transaction_size}"));

            rejected_count_bar.set_pos(u64::try_from(rejected_count).expect("fits in u64"));
        }
    }

    /// Disable metrics for the mempool.
    fn disable_metrics(&self) {
        #[cfg(feature = "progress-bar")]
        {
            if let Some(bar) = self.queued_count_bar {
                bar.close()
            }
            if let Some(bar) = self.transaction_count_bar {
                bar.close()
            }
            if let Some(bar) = self.transaction_cost_bar {
                bar.close()
            }
            if let Some(bar) = self.rejected_count_bar {
                bar.close()
            }
        }
    }
}

impl Service<Request> for Mempool {
    type Response = Response;
    type Error = BoxError;
    type Future =
        Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send + 'static>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let is_caught_up_to_start = self.is_caught_up_to_start();
        let should_check_tip = self.is_enabled() || is_caught_up_to_start;
        let tip_action = should_check_tip
            .then(|| self.chain_tip_change.last_tip_change())
            .flatten();

        // TODO: Consider broadcasting a `MempoolChange` when the mempool is disabled.
        let is_state_changed = self.update_state(tip_action.as_ref(), is_caught_up_to_start);

        tracing::trace!(is_enabled = ?self.is_enabled(), ?is_state_changed, "started polling the mempool...");

        // When the mempool is disabled we still return that the service is ready.
        // Otherwise, callers could block waiting for the mempool to be enabled.
        if !self.is_enabled() {
            self.update_metrics();

            return Poll::Ready(Ok(()));
        }

        // Clear the mempool and cancel downloads if there has been a chain tip reset.
        //
        // But if the mempool was just freshly enabled,
        // skip resetting and removing mined transactions for this tip.
        let reset_tip_action = match tip_action.as_ref() {
            Some(reset_tip_action @ TipAction::Reset { .. }) if !is_state_changed => {
                Some(reset_tip_action)
            }
            _ => None,
        };

        if let Some(reset_tip_action) = reset_tip_action {
            info!(
                tip_height = ?reset_tip_action.best_tip_height(),
                "resetting mempool: switched best chain, skipped blocks, or activated network upgrade or soft fork"
            );

            let previous_state = self.active_state.take();
            let tx_retries = previous_state.transaction_retry_requests();

            // Use the same code for dropping and resetting the mempool,
            // to avoid subtle bugs.
            //
            // Drop the current contents of the state,
            // cancelling any pending download tasks,
            // and dropping completed verification results.
            std::mem::drop(previous_state);

            // Re-initialise an empty state.
            //
            // This deliberately bypasses the initial-activation gate in `update_state()`:
            // the mempool was already active when the reset arrived, and a
            // far-from-tip sync status must not disable an already-active mempool
            // (it can be triggered by lower-work forks, stale peers, or peers on
            // incompatible consensus rules).
            self.enable_at_tip(reset_tip_action);

            // Re-verify the transactions that were pending or valid at the previous tip.
            // This saves us the time and data needed to re-download them.
            if let ActiveState::Enabled {
                tx_downloads,
                last_seen_tip_hash,
                ..
            } = &mut self.active_state
            {
                info!(
                    transactions = tx_retries.len(),
                    "re-verifying mempool transactions after a chain fork"
                );

                for tx in tx_retries {
                    // This is just an efficiency optimisation, so we don't care if queueing
                    // transaction requests fails.
                    let _result = tx_downloads.download_if_needed_and_verify_with_tip(
                        tx,
                        None,
                        None,
                        Some(*last_seen_tip_hash),
                    );
                }
            }

            self.update_metrics();

            return Poll::Ready(Ok(()));
        }

        if let ActiveState::Enabled {
            storage,
            tx_downloads,
            last_seen_tip_hash,
        } = &mut self.active_state
        {
            // Collect inserted transaction ids.
            let mut send_to_peers_ids = HashSet::<_>::new();
            let mut invalidated_ids = HashSet::<_>::new();
            let mut mined_mempool_ids = HashSet::<_>::new();

            let best_tip = self.latest_chain_tip.best_tip_height_and_hash();
            let best_tip_height = best_tip.map(|(height, _)| height);
            let effective_tip_hash = match tip_action.as_ref() {
                Some(TipAction::Grow { block }) => block.hash,
                _ => *last_seen_tip_hash,
            };

            // Clean up completed download tasks and add to mempool if successful.
            while let Poll::Ready(Some(result)) = pin!(&mut *tx_downloads).poll_next(cx) {
                match result {
                    Ok(Ok((tx, spent_mempool_outpoints, expected_tip_height, rsp_tx))) => {
                        // # Correctness:
                        //
                        // It's okay to use tip height here instead of the tip hash since
                        // chain_tip_change.last_tip_change() returns a `TipAction::Reset` when
                        // the best chain changes (which is the only way to stay at the same height), and the
                        // mempool re-verifies all pending tx_downloads when there's a `TipAction::Reset`.
                        //
                        // This also makes the stored height the tip height the transaction was
                        // verified on, which block verification relies on when it reuses the
                        // mempool's verification. See `VerifiedUnminedTx::height`.
                        if best_tip_height == expected_tip_height {
                            let tx_id = tx.transaction.id;
                            let (insert_result, evicted_ids) = storage.insert_and_evict(
                                tx,
                                spent_mempool_outpoints,
                                best_tip_height,
                            );

                            tracing::trace!(
                                ?insert_result,
                                ?evicted_ids,
                                "got Ok(_) transaction verify, tried to store",
                            );

                            for &evicted_id in &evicted_ids {
                                send_to_peers_ids.remove(&evicted_id);
                            }
                            invalidated_ids.extend(evicted_ids);

                            if let Ok(inserted_id) = insert_result {
                                // Save transaction ids that we will send to peers
                                send_to_peers_ids.insert(inserted_id);
                            } else {
                                invalidated_ids.insert(tx_id);
                            }

                            // Send the result to responder channel if one was provided.
                            if let Some(rsp_tx) = rsp_tx {
                                let _ = rsp_tx
                                    .send(insert_result.map(|_| ()).map_err(|err| err.into()));
                            }
                        } else {
                            tracing::trace!("chain grew during tx verification, retrying ..",);

                            // We don't care if re-queueing the transaction request fails.
                            let _result = tx_downloads.download_if_needed_and_verify_with_tip(
                                tx.transaction.into(),
                                None,
                                rsp_tx,
                                Some(effective_tip_hash),
                            );
                        }
                    }
                    Ok(Err(boxed_err)) => {
                        let (tx_id, error) = *boxed_err;
                        if let TransactionDownloadVerifyError::Invalid {
                            error,
                            advertiser_addr: Some(advertiser_addr),
                            transaction_upgrade,
                            verification_height,
                            ..
                        } = &error
                        {
                            let score = adjusted_mempool_misbehavior_score(
                                error,
                                *transaction_upgrade,
                                *verification_height,
                                &self.network,
                            );

                            if score != 0 {
                                let _ =
                                    self.misbehavior_sender.try_send(zn::MisbehaviorReport::new(
                                        *advertiser_addr,
                                        score,
                                        format!("invalid mempool transaction {tx_id}: {error}"),
                                    ));
                            }
                        };

                        tracing::debug!(?tx_id, ?error, "mempool transaction failed to verify");

                        metrics::counter!("mempool.failed.verify.tasks.total", "reason" => error.metric_label()).increment(1);

                        invalidated_ids.insert(tx_id);
                        storage.reject_if_needed_at_tip(
                            tx_id,
                            error,
                            best_tip,
                            Some(effective_tip_hash),
                        );
                    }
                    Err((tx_id, _elapsed)) => {
                        tracing::info!(
                            ?tx_id,
                            "mempool transaction failed to verify due to timeout"
                        );

                        invalidated_ids.insert(tx_id);

                        metrics::counter!("mempool.failed.verify.tasks.total", "reason" => "timeout").increment(1);
                    }
                };
            }

            // Handle best chain tip changes
            if let Some(TipAction::Grow { block }) = tip_action {
                tracing::trace!(block_height = ?block.height, "handling blocks added to tip");
                *last_seen_tip_hash = block.hash;
                let cleanup_start = std::time::Instant::now();

                // Cancel downloads/verifications/storage of transactions
                // with the same mined IDs as recently mined transactions.
                let mined_ids = block.transaction_hashes.iter().cloned().collect();
                tx_downloads.cancel(&mined_ids);
                storage.clear_mined_dependencies(&mined_ids);

                let storage::RemovedTransactionIds { mined, invalidated } = storage
                    .reject_and_remove_same_effects_with_hashes(
                        &mined_ids,
                        &block.transaction_hashes,
                        block.transactions,
                    );

                // Clear any transaction rejections if they might have become valid after
                // the new block was added to the tip.
                storage.clear_tip_rejections();
                metrics::histogram!("mempool.tip_cleanup.duration_seconds")
                    .record(cleanup_start.elapsed().as_secs_f64());

                mined_mempool_ids.extend(mined);
                invalidated_ids.extend(invalidated);
            }

            // Remove expired transactions from the mempool.
            //
            // Lock times never expire, because block times are strictly increasing.
            // So we don't need to check them here.
            if let Some(tip_height) = best_tip_height {
                let expiry_start = std::time::Instant::now();
                let expired_transactions = storage.remove_expired_transactions(tip_height);
                metrics::histogram!("mempool.expiry.duration_seconds")
                    .record(expiry_start.elapsed().as_secs_f64());
                // Remove transactions that are expired from the peers list
                send_to_peers_ids =
                    Self::remove_expired_from_peer_list(&send_to_peers_ids, &expired_transactions);

                if !expired_transactions.is_empty() {
                    tracing::debug!(
                        ?expired_transactions,
                        "removed expired transactions from the mempool",
                    );

                    invalidated_ids.extend(expired_transactions);
                }
            }

            // Send transactions that were not rejected nor expired to peers and RPC listeners.
            if !send_to_peers_ids.is_empty() {
                tracing::trace!(
                    ?send_to_peers_ids,
                    "sending new transactions to peers and RPC listeners"
                );

                // A send fails only when the broadcast channel has no
                // subscribers, which is a normal state the mempool must
                // tolerate: the gossip and indexer tasks are downstream
                // consumers of this feed, and mempool liveness must not depend
                // on them staying subscribed. Discard the result so a momentary
                // absence of subscribers does not make `poll_ready()` return a
                // service-fatal error. See #10689.
                let _ = self
                    .transaction_sender
                    .send(MempoolChange::added(send_to_peers_ids));
            }

            // Send transactions that were rejected to RPC listeners.
            if !invalidated_ids.is_empty() {
                tracing::trace!(
                    ?invalidated_ids,
                    "sending invalidated transactions to RPC listeners"
                );

                // See the `MempoolChange::added` send above: a missing
                // subscriber is not a fatal condition. See #10689.
                let _ = self
                    .transaction_sender
                    .send(MempoolChange::invalidated(invalidated_ids));
            }

            // Send transactions that were mined onto the best chain to RPC listeners.
            if !mined_mempool_ids.is_empty() {
                tracing::trace!(
                    ?mined_mempool_ids,
                    "sending mined transactions to RPC listeners"
                );

                // See the `MempoolChange::added` send above: a missing
                // subscriber is not a fatal condition. See #10689.
                let _ = self
                    .transaction_sender
                    .send(MempoolChange::mined(mined_mempool_ids));
            }
        }

        self.update_metrics();

        Poll::Ready(Ok(()))
    }

    /// Call the mempool service.
    ///
    /// Errors indicate that the peer has done something wrong or unexpected,
    /// and will cause callers to disconnect from the remote peer.
    #[instrument(name = "mempool", skip(self, req))]
    fn call(&mut self, req: Request) -> Self::Future {
        match &mut self.active_state {
            ActiveState::Enabled {
                storage,
                tx_downloads,
                last_seen_tip_hash,
            } => match req {
                // Queries
                Request::TransactionIds => {
                    trace!(?req, "got mempool request");

                    let res: HashSet<_> = storage.tx_ids().collect();

                    trace!(?req, res_count = ?res.len(), "answered mempool request");

                    async move { Ok(Response::TransactionIds(res)) }.boxed()
                }

                Request::TransactionsById(ref ids) => {
                    trace!(?req, "got mempool request");

                    let res: Vec<_> = storage.transactions_exact(ids.clone()).cloned().collect();

                    trace!(?req, res_count = ?res.len(), "answered mempool request");

                    async move { Ok(Response::Transactions(res)) }.boxed()
                }
                Request::TransactionsByMinedId(ref ids) => {
                    trace!(?req, "got mempool request");

                    let res: Vec<_> = storage
                        .transactions_same_effects(ids.clone())
                        .cloned()
                        .collect();

                    trace!(?req, res_count = ?res.len(), "answered mempool request");

                    async move { Ok(Response::Transactions(res)) }.boxed()
                }
                Request::VerifiedTransactionsForBlock {
                    transaction_hashes,
                    parent_hash,
                } => {
                    let transactions = if *last_seen_tip_hash == parent_hash
                        && transaction_hashes.len()
                            <= usize::try_from(Transaction::max_allocation())
                                .expect("the block size keeps this limit far below usize::MAX")
                    {
                        transaction_hashes
                            .iter()
                            .filter_map(|hash| {
                                storage
                                    .transactions()
                                    .get(hash)
                                    .map(|tx| (*hash, tx.clone()))
                            })
                            .collect()
                    } else {
                        Default::default()
                    };

                    async move { Ok(Response::VerifiedTransactionsForBlock(transactions)) }.boxed()
                }
                Request::TransactionWithDepsByMinedId(tx_id) => {
                    trace!(?req, "got mempool request");

                    let res = if let Some((transaction, dependencies)) =
                        storage.transaction_with_deps(tx_id)
                    {
                        Ok(Response::TransactionWithDeps {
                            transaction,
                            dependencies,
                        })
                    } else {
                        Err("transaction not found in mempool".into())
                    };

                    trace!(?req, ?res, "answered mempool request");

                    async move { res }.boxed()
                }

                Request::AwaitOutput(outpoint) => {
                    trace!(?req, "got mempool request");

                    if let Some(output) = storage.created_output(&outpoint) {
                        storage.pending_outputs.respond(&outpoint, output.clone());
                        trace!("answered mempool request");
                        return async move { Ok(Response::UnspentOutput(output)) }.boxed();
                    }

                    if storage.is_rejected_same_effects(&outpoint.hash) {
                        trace!(?req, "rejected AwaitOutput for rejected transaction");
                        return async move {
                            Err(TransactionError::TransparentInputNotFound.into())
                        }
                        .boxed();
                    }

                    let response_fut = storage.pending_outputs.queue(outpoint);

                    trace!("answered mempool request");

                    response_fut.boxed()
                }

                Request::FullTransactions => {
                    trace!(?req, "got mempool request");

                    let transactions: Vec<_> = storage.transactions().values().cloned().collect();
                    let transaction_dependencies = storage.transaction_dependencies().clone();

                    trace!(?req, transactions_count = ?transactions.len(), "answered mempool request");

                    let response = Response::FullTransactions {
                        transactions,
                        transaction_dependencies,
                        last_seen_tip_hash: *last_seen_tip_hash,
                    };

                    async move { Ok(response) }.boxed()
                }

                Request::RejectedTransactionIds(ref ids) => {
                    trace!(?req, "got mempool request");

                    let res = storage.rejected_transactions(ids.clone()).collect();

                    trace!(?req, ?res, "answered mempool request");

                    async move { Ok(Response::RejectedTransactionIds(res)) }.boxed()
                }

                // Queue mempool candidates
                Request::Queue(gossiped_txs) => {
                    trace!(req_count = ?gossiped_txs.len(), "got mempool Queue request");

                    let rsp: Vec<Result<oneshot::Receiver<Result<(), BoxError>>, BoxError>> =
                        gossiped_txs
                            .into_iter()
                            .map(
                                |gossiped_tx| -> Result<
                                    oneshot::Receiver<Result<(), BoxError>>,
                                    MempoolError,
                                > {
                                    let (rsp_tx, rsp_rx) = oneshot::channel();
                                    storage.should_download_or_verify(gossiped_tx.id())?;
                                    tx_downloads.download_if_needed_and_verify_with_tip(
                                        gossiped_tx,
                                        None,
                                        Some(rsp_tx),
                                        Some(*last_seen_tip_hash),
                                    )?;

                                    Ok(rsp_rx)
                                },
                            )
                            .map(|result| result.map_err(BoxError::from))
                            .collect();

                    // We've added transactions to the queue
                    self.update_metrics();

                    async move { Ok(Response::Queued(rsp)) }.boxed()
                }

                // Queue candidates received from a specific peer (advertised IDs
                // or a directly pushed transaction). Per-peer accounting is
                // enforced inside the downloader.
                Request::QueueFromPeer { candidates, source } => {
                    trace!(req_count = ?candidates.len(), ?source, "got mempool QueueFromPeer request");

                    for candidate in candidates {
                        if storage.should_download_or_verify(candidate.id()).is_err() {
                            continue;
                        }
                        let _ = tx_downloads.download_if_needed_and_verify_with_tip(
                            candidate,
                            Some(source),
                            None,
                            Some(*last_seen_tip_hash),
                        );
                    }

                    self.update_metrics();

                    async move { Ok(Response::Queued(Vec::new())) }.boxed()
                }

                // Store successfully downloaded and verified transactions in the mempool
                Request::CheckForVerifiedTransactions => {
                    trace!(?req, "got mempool request");

                    // Queue checks also reap abandoned waiters when the chain tip stalls.
                    storage.pending_outputs.prune();

                    // Verified transactions were collected in poll_ready.
                    async move { Ok(Response::CheckedForVerifiedTransactions) }.boxed()
                }

                // Summary statistics for the mempool: count, total size, and memory usage.
                //
                // Used by the `getmempoolinfo` RPC method
                Request::QueueStats => {
                    trace!(?req, "got mempool request");

                    let size = storage.transaction_count();

                    let bytes = storage.total_serialized_size();

                    let usage = bytes; // TODO: Placeholder, should be fixed later

                    // TODO: Set to Some(true) on regtest once network info is available.
                    let fully_notified = None;

                    trace!(size, bytes, usage, "answered mempool request");

                    async move {
                        Ok(Response::QueueStats {
                            size,
                            bytes,
                            usage,
                            fully_notified,
                        })
                    }
                    .boxed()
                }
                Request::UnspentOutput(outpoint) => {
                    trace!(?req, "got mempool request");

                    if storage.has_spent_outpoint(&outpoint) {
                        trace!(?req, "answered mempool request");

                        return async move {
                            Ok(Response::TransparentOutput(Some(CreatedOrSpent::Spent)))
                        }
                        .boxed();
                    }

                    if let Some((tx_version, output)) = storage
                        .transactions()
                        .get(&outpoint.hash)
                        .map(|tx| tx.transaction.transaction.clone())
                        .and_then(|tx| {
                            tx.outputs()
                                .get(outpoint.index as usize)
                                .map(|output| (tx.version(), output.clone()))
                        })
                    {
                        trace!(?req, "answered mempool request");

                        let last_seen_hash = *last_seen_tip_hash;
                        return async move {
                            Ok(Response::TransparentOutput(Some(CreatedOrSpent::Created {
                                output,
                                tx_version,
                                last_seen_hash,
                            })))
                        }
                        .boxed();
                    }

                    trace!(?req, "answered mempool request");

                    async move { Ok(Response::TransparentOutput(None)) }.boxed()
                }
            },
            ActiveState::Disabled => {
                // TODO: add the name of the request, but not the content,
                //       like the command() or Display impls of network requests
                trace!("got mempool request while mempool is disabled");

                // We can't return an error since that will cause a disconnection
                // by the peer connection handler. Therefore, return successful
                // empty responses.

                let resp = match req {
                    // Return empty responses for queries.
                    Request::TransactionIds => Response::TransactionIds(Default::default()),

                    Request::TransactionsById(_) => Response::Transactions(Default::default()),
                    Request::TransactionsByMinedId(_) => Response::Transactions(Default::default()),
                    Request::VerifiedTransactionsForBlock { .. } => {
                        Response::VerifiedTransactionsForBlock(Default::default())
                    }
                    Request::TransactionWithDepsByMinedId(_)
                    | Request::AwaitOutput(_)
                    | Request::UnspentOutput(_) => {
                        return async move {
                            Err("mempool is not active: wait for Zebra to sync to the tip".into())
                        }
                        .boxed()
                    }

                    Request::FullTransactions => {
                        return async move {
                            Err("mempool is not active: wait for Zebra to sync to the tip".into())
                        }
                        .boxed()
                    }

                    Request::RejectedTransactionIds(_) => {
                        Response::RejectedTransactionIds(Default::default())
                    }

                    // Don't queue mempool candidates, because there is no queue.
                    Request::Queue(gossiped_txs) => Response::Queued(
                        // Special case; we can signal the error inside the response,
                        // because the inbound service ignores inner errors.
                        iter::repeat_n(MempoolError::Disabled, gossiped_txs.len())
                            .map(BoxError::from)
                            .map(Err)
                            .collect(),
                    ),

                    // Drop peer-advertised txids when the mempool is disabled.
                    Request::QueueFromPeer { .. } => Response::Queued(Vec::new()),

                    // Check if the mempool should be enabled.
                    // This request makes sure mempools are debug-enabled in the acceptance tests.
                    Request::CheckForVerifiedTransactions => {
                        // all the work for this request is done in poll_ready
                        Response::CheckedForVerifiedTransactions
                    }

                    // Return empty mempool stats
                    Request::QueueStats => Response::QueueStats {
                        size: 0,
                        bytes: 0,
                        usage: 0,
                        fully_notified: None,
                    },
                };

                async move { Ok(resp) }.boxed()
            }
        }
    }
}

impl Drop for Mempool {
    fn drop(&mut self) {
        self.disable_metrics();
    }
}
