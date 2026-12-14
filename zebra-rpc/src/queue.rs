//! Transaction Queue.
//!
//! Transactions sent from RPC methods that fail with a transient or retryable error
//! are added to this queue for retries across upcoming blocks (for example, when
//! spending outputs that have not been mined yet).
//!
//! The [`Queue`] is an `IndexMap` of transactions with insertion timestamps.
//! We use this data type because we want the transactions in the queue to stay in order.
//! The [`Runner`] component processes queued transactions in [`Runner::run()`].

use std::{collections::HashSet, error::Error as StdError, sync::Arc};

use chrono::Duration;
use futures::{stream::FuturesUnordered, FutureExt, StreamExt};
use indexmap::IndexMap;
use tokio::{
    sync::{
        broadcast::{self, error::TryRecvError},
        oneshot,
    },
    time::Instant,
};

use tower::{Service, ServiceExt};

use zebra_chain::{
    block::Height,
    chain_tip::ChainTip,
    parameters::{Network, NetworkUpgrade},
    transaction::{Transaction, UnminedTx, UnminedTxId},
};
use zebra_consensus::error::TransactionError;
use zebra_node_services::{
    mempool::{Gossip, NonRetryableError, Request, Response},
    BoxError,
};
use zebra_state::{ReadRequest, ReadResponse, ValidateContextError};

#[cfg(test)]
mod tests;

/// The approximate target number of blocks a transaction can be in the queue.
const NUMBER_OF_BLOCKS_TO_EXPIRE: i64 = 5;

/// Size of the queue and channel.
pub const CHANNEL_AND_QUEUE_CAPACITY: usize = 20;

/// The height to use in spacing calculation if we don't have a chain tip.
const NO_CHAIN_TIP_HEIGHT: Height = Height(1);

/// Returns `true` if `unmined_tx` satisfies coin-independent mempool standardness size limits and
/// `err` (when present) is transient or tip-dependent.
pub(crate) fn should_retry_submission(
    unmined_tx: &UnminedTx,
    err: Option<&(dyn StdError + 'static)>,
) -> bool {
    has_standard_retry_sizes(unmined_tx) && err.is_none_or(is_retryable_mempool_error)
}

/// Returns `true` if `unmined_tx` stays within the coin-independent standard transaction size and
/// input-script size limits.
///
/// Transactions exceeding [`MAX_STANDARD_TX_SIZE`], carrying a legacy `scriptSig` above
/// [`MAX_STANDARD_SCRIPTSIG_SIZE`], or carrying a post-quantum unlock script above
/// [`MAX_STANDARD_PQ_SCRIPTSIG_SIZE`] can never enter the mempool on future blocks, even when
/// their spent outputs are currently missing.
///
/// [`MAX_STANDARD_TX_SIZE`]: zebra_consensus::transaction::check::MAX_STANDARD_TX_SIZE
/// [`MAX_STANDARD_SCRIPTSIG_SIZE`]: zebra_consensus::transaction::check::MAX_STANDARD_SCRIPTSIG_SIZE
/// [`MAX_STANDARD_PQ_SCRIPTSIG_SIZE`]: zebra_consensus::transaction::check::MAX_STANDARD_PQ_SCRIPTSIG_SIZE
pub(crate) fn has_standard_retry_sizes(unmined_tx: &UnminedTx) -> bool {
    use zebra_chain::transparent;
    use zebra_consensus::transaction::check::{
        MAX_STANDARD_PQ_SCRIPTSIG_SIZE, MAX_STANDARD_SCRIPTSIG_SIZE, MAX_STANDARD_TX_SIZE,
    };

    if unmined_tx.size > MAX_STANDARD_TX_SIZE {
        return false;
    }

    let tx = unmined_tx.transaction.as_ref();
    let legacy_scripts_ok = tx.inputs().iter().all(|input| match input {
        transparent::Input::PrevOut { unlock_script, .. } => {
            unlock_script.as_raw_bytes().len() <= MAX_STANDARD_SCRIPTSIG_SIZE
        }
        transparent::Input::Coinbase { .. } => true,
    });

    legacy_scripts_ok
        && tx
            .pq_unlock_scripts()
            .all(|unlock_script| unlock_script.len() <= MAX_STANDARD_PQ_SCRIPTSIG_SIZE)
}

/// Returns `true` if a failed mempool submission should be retained in [`Queue`] and retried
/// on subsequent blocks.
///
/// Permanent consensus or standardness rejections and already-present transactions return `false`
/// so large (up to ~2 MB) invalid V7 post-quantum transactions do not occupy retry slots or
/// re-run verification across blocks.
pub(crate) fn is_retryable_mempool_error(mut err: &(dyn StdError + 'static)) -> bool {
    loop {
        if err.downcast_ref::<NonRetryableError>().is_some() {
            return false;
        }

        if let Some(tx_error) = err.downcast_ref::<TransactionError>() {
            return is_retryable_transaction_error(tx_error);
        }

        match err.source() {
            Some(source) => err = source,
            None => return true,
        }
    }
}

/// Returns `true` if `err` is a tip-dependent missing-input, lock-time, coinbase-maturity,
/// unknown-anchor, or transient internal service failure that can succeed after upcoming blocks
/// are committed.
fn is_retryable_transaction_error(err: &TransactionError) -> bool {
    match err {
        TransactionError::TransparentInputNotFound
        | TransactionError::LockedUntilAfterBlockHeight(_)
        | TransactionError::LockedUntilAfterBlockTime(_)
        | TransactionError::ImmatureTransparentCoinbaseSpend { .. }
        | TransactionError::ValidateMempoolLockTimeError(_)
        | TransactionError::InternalDowncastError(_) => true,
        TransactionError::ValidateContextError(context_err) => matches!(
            **context_err,
            ValidateContextError::MissingTransparentOutput { .. }
                | ValidateContextError::ImmatureTransparentCoinbaseSpend { .. }
                | ValidateContextError::UnknownSproutAnchor { .. }
                | ValidateContextError::UnknownSaplingAnchor { .. }
                | ValidateContextError::UnknownOrchardAnchor { .. }
                | ValidateContextError::UnknownIronwoodAnchor { .. }
        ),
        _ => false,
    }
}

#[derive(Clone, Debug)]
/// The queue is a container of transactions that are going to be
/// sent to the mempool again.
pub struct Queue {
    transactions: IndexMap<UnminedTxId, (Arc<Transaction>, Instant)>,
}

#[derive(Debug)]
/// The runner will make the processing of the transactions in the queue.
pub struct Runner {
    queue: Queue,
    receiver: broadcast::Receiver<UnminedTx>,
    tip_height: Height,
}

impl Queue {
    /// Start a new queue
    pub fn start() -> (Runner, broadcast::Sender<UnminedTx>) {
        let (sender, receiver) = broadcast::channel(CHANNEL_AND_QUEUE_CAPACITY);

        let queue = Queue {
            transactions: IndexMap::new(),
        };

        let runner = Runner {
            queue,
            receiver,
            tip_height: Height(0),
        };

        (runner, sender)
    }

    /// Get the transactions in the queue.
    pub fn transactions(&self) -> IndexMap<UnminedTxId, (Arc<Transaction>, Instant)> {
        self.transactions.clone()
    }

    /// Insert a transaction into the queue if no entry with the same mined `txid` is already
    /// queued.
    ///
    /// Keeping the first-seen variant prevents an unverified witness-malleated duplicate from
    /// overwriting a pending transaction before its missing inputs arrive, while limiting each
    /// `txid` to at most one retry slot.
    pub fn insert(&mut self, unmined_tx: UnminedTx) {
        let mined_id = unmined_tx.id.mined_id();
        if self.transactions.keys().any(|id| id.mined_id() == mined_id) {
            return;
        }

        self.transactions
            .insert(unmined_tx.id, (unmined_tx.transaction, Instant::now()));

        // remove if queue is over capacity
        if self.transactions.len() > CHANNEL_AND_QUEUE_CAPACITY {
            self.remove_first();
        }
    }

    /// Remove a transaction from the queue.
    pub fn remove(&mut self, unmined_id: UnminedTxId) {
        self.transactions.shift_remove(&unmined_id);
    }

    /// Remove the oldest transaction from the queue.
    pub fn remove_first(&mut self) {
        self.transactions.shift_remove_index(0);
    }
}

impl Runner {
    /// Get the queue transactions as a `HashSet` of unmined ids.
    fn transactions_as_hash_set(&self) -> HashSet<UnminedTxId> {
        let transactions = self.queue.transactions();
        transactions.iter().map(|t| *t.0).collect()
    }

    /// Get the queue transactions as a `Vec` of transactions.
    #[cfg(test)]
    fn transactions_as_vec(&self) -> Vec<Arc<Transaction>> {
        let transactions = self.queue.transactions();
        transactions.iter().map(|t| t.1 .0.clone()).collect()
    }

    /// Update the `tip_height` field with a new height.
    pub fn update_tip_height(&mut self, height: Height) {
        self.tip_height = height;
    }

    /// Retry sending to mempool if needed.
    ///
    /// Creates a loop that will run each time a new block is mined.
    /// In this loop, get the transactions that are in the queue and:
    /// - Check if they (or a same-`txid` witness variant) are now in the mempool and if so,
    ///   delete the transaction from the queue.
    /// - Check if the transaction (or a same-`txid` witness variant) is now part of a block
    ///   in the state and if so, delete the transaction from the queue.
    /// - With the transactions left in the queue, retry sending them to the mempool,
    ///   removing any that succeed or fail with a permanent rejection.
    ///
    /// Additionally, each iteration of the above loop will receive and insert to the queue
    /// transactions that are pending in the channel.
    pub async fn run<Mempool, State, Tip>(
        mut self,
        mempool: Mempool,
        state: State,
        tip: Tip,
        network: Network,
    ) where
        Mempool: Service<Request, Response = Response, Error = BoxError> + Clone + 'static,
        State: Service<ReadRequest, Response = ReadResponse, Error = zebra_state::BoxError>
            + Clone
            + Send
            + Sync
            + 'static,
        Tip: ChainTip + Clone + Send + Sync + 'static,
    {
        let mut pending_retries = FuturesUnordered::new();
        let mut in_flight_ids = HashSet::new();

        loop {
            // if we don't have a chain use `NO_CHAIN_TIP_HEIGHT` to get block spacing
            let tip_height = match tip.best_tip_height() {
                Some(height) => height,
                _ => NO_CHAIN_TIP_HEIGHT,
            };

            // get spacing between blocks
            let spacing = NetworkUpgrade::target_spacing_for_height(&network, tip_height);

            // Poll in-flight retry receivers while sleeping until the next block-spacing tick so a
            // 60s mempool `AwaitOutput` wait never delays the retry cadence or starves other
            // queued transactions.
            let sleep =
                tokio::time::sleep(spacing.to_std().expect("should never be less than zero"));
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    biased;
                    Some((unmined_id, outcome)) = pending_retries.next(), if !pending_retries.is_empty() => {
                        in_flight_ids.remove(&unmined_id);
                        if Self::should_evict_after_retry_outcome(outcome) {
                            self.queue.remove(unmined_id);
                        }
                    }
                    () = &mut sleep => break,
                }
            }

            // Drain any additional retry receivers that resolved on the same tick.
            while let Some(Some((unmined_id, outcome))) = pending_retries.next().now_or_never() {
                in_flight_ids.remove(&unmined_id);
                if Self::should_evict_after_retry_outcome(outcome) {
                    self.queue.remove(unmined_id);
                }
            }

            // get transactions from the channel
            loop {
                let tx = match self.receiver.try_recv() {
                    Ok(tx) => tx,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Lagged(skipped_count)) => {
                        tracing::info!("sendrawtransaction queue was full: skipped {skipped_count} transactions");
                        continue;
                    }
                    Err(TryRecvError::Closed) => {
                        tracing::info!(
                            "sendrawtransaction queue was closed: is Zebra shutting down?"
                        );
                        return;
                    }
                };

                self.queue.insert(tx.clone());
            }

            // skip some work if stored tip height is the same as the one arriving
            // TODO: check tip block hashes instead, so we always retry when there is a chain fork (these are rare)
            if tip_height != self.tip_height {
                // update the chain tip
                self.update_tip_height(tip_height);

                if !self.queue.transactions().is_empty() {
                    // remove what is expired
                    self.remove_expired(spacing);

                    // remove if any of the queued transactions is now in the mempool
                    let in_mempool =
                        Self::check_mempool(mempool.clone(), self.transactions_as_hash_set()).await;
                    self.remove_committed(in_mempool);

                    // remove if any of the queued transactions is now in the state
                    let in_state =
                        Self::check_state(state.clone(), self.transactions_as_hash_set()).await;
                    self.remove_committed(in_state);

                    // retry queued transactions that do not still have a prior retry in flight,
                    // evicting any that immediately succeed or permanently fail
                    let candidates: Vec<Arc<Transaction>> = self
                        .queue
                        .transactions()
                        .into_iter()
                        .filter_map(|(id, (tx, _))| (!in_flight_ids.contains(&id)).then_some(tx))
                        .collect();

                    let (_, finished, receivers) =
                        Self::dispatch_retries(mempool.clone(), candidates).await;
                    self.remove_committed(finished);

                    for (unmined_id, mut rsp_rx) in receivers {
                        match rsp_rx.try_recv() {
                            Ok(outcome) => {
                                if Self::should_evict_after_retry_outcome(Ok(outcome)) {
                                    self.queue.remove(unmined_id);
                                }
                            }
                            Err(oneshot::error::TryRecvError::Closed) => {}
                            Err(oneshot::error::TryRecvError::Empty) => {
                                in_flight_ids.insert(unmined_id);
                                pending_retries.push(async move { (unmined_id, rsp_rx.await) });
                            }
                        }
                    }
                }
            }
        }
    }

    /// Remove transactions that are expired according to number of blocks and current spacing between blocks.
    fn remove_expired(&mut self, spacing: Duration) {
        // Have some extra time to make sure we re-submit each transaction `NUMBER_OF_BLOCKS_TO_EXPIRE`
        // times, as the main loop also takes some time to run.
        let extra_time = Duration::seconds(5);

        let duration_to_expire =
            Duration::seconds(NUMBER_OF_BLOCKS_TO_EXPIRE * spacing.num_seconds()) + extra_time;
        let transactions = self.queue.transactions();
        let now = Instant::now();

        for tx in transactions.iter() {
            let tx_time =
                tx.1 .1
                    .checked_add(
                        duration_to_expire
                            .to_std()
                            .expect("should never be less than zero"),
                    )
                    .expect("this is low numbers, should always be inside bounds");

            if now > tx_time {
                self.queue.remove(*tx.0);
            }
        }
    }

    /// Remove transactions from the queue that had been inserted to the state or the mempool.
    fn remove_committed(&mut self, to_remove: HashSet<UnminedTxId>) {
        for r in to_remove {
            self.queue.remove(r);
        }
    }

    /// Check the mempool for given transactions by mined `txid`.
    ///
    /// Returns queued [`UnminedTxId`]s whose `mined_id()` is already present in the mempool,
    /// including when a different witness variant of the same V5+ transaction entered the mempool.
    async fn check_mempool<Mempool>(
        mempool: Mempool,
        transactions: HashSet<UnminedTxId>,
    ) -> HashSet<UnminedTxId>
    where
        Mempool: Service<Request, Response = Response, Error = BoxError> + Clone + 'static,
    {
        let mut response = HashSet::new();

        if !transactions.is_empty() {
            let mined_ids = transactions.iter().map(UnminedTxId::mined_id).collect();
            let request = Request::TransactionsByMinedId(mined_ids);

            // ignore any error coming from the mempool
            let mempool_response = mempool.oneshot(request).await;
            if let Ok(Response::Transactions(txs)) = mempool_response {
                let mempool_mined_ids: HashSet<_> =
                    txs.into_iter().map(|tx| tx.id.mined_id()).collect();
                for tx_id in transactions {
                    if mempool_mined_ids.contains(&tx_id.mined_id()) {
                        response.insert(tx_id);
                    }
                }
            }
        }

        response
    }

    /// Check the state for given transactions.
    ///
    /// Returns queued [`UnminedTxId`]s whose `mined_id()` has been mined in the best chain,
    /// even if a different witness variant of the same V5+ transaction was mined.
    async fn check_state<State>(
        state: State,
        transactions: HashSet<UnminedTxId>,
    ) -> HashSet<UnminedTxId>
    where
        State: Service<ReadRequest, Response = ReadResponse, Error = zebra_state::BoxError>
            + Clone
            + Send
            + Sync
            + 'static,
    {
        let mut response = HashSet::new();

        for t in transactions {
            let request = ReadRequest::Transaction(t.mined_id());

            // ignore any error coming from the state
            let state_response = state.clone().oneshot(request).await;
            if let Ok(ReadResponse::Transaction(Some(_))) = state_response {
                response.insert(t);
            }
        }

        response
    }

    /// Retry sending given transactions to mempool.
    ///
    /// Returns the transaction ids that were retried.
    #[cfg(test)]
    async fn retry<Mempool>(
        mempool: Mempool,
        transactions: Vec<Arc<Transaction>>,
    ) -> HashSet<UnminedTxId>
    where
        Mempool: Service<Request, Response = Response, Error = BoxError> + Clone + 'static,
    {
        Self::dispatch_retries(mempool, transactions).await.0
    }

    /// Returns `true` if a completed mempool retry receiver indicates the transaction should be
    /// evicted from [`Queue`] (either admitted into the mempool or rejected permanently).
    fn should_evict_after_retry_outcome(
        outcome: Result<Result<(), BoxError>, oneshot::error::RecvError>,
    ) -> bool {
        match outcome {
            Ok(Ok(())) => true,
            Ok(Err(err)) if !is_retryable_mempool_error(err.as_ref()) => true,
            Ok(Err(_)) | Err(_) => false,
        }
    }

    /// Dispatch `Request::Queue` retries to `mempool` without awaiting verification completion
    /// inline, returning `(retried, immediate_finished, pending_receivers)`.
    async fn dispatch_retries<Mempool>(
        mempool: Mempool,
        transactions: Vec<Arc<Transaction>>,
    ) -> (
        HashSet<UnminedTxId>,
        HashSet<UnminedTxId>,
        Vec<(UnminedTxId, oneshot::Receiver<Result<(), BoxError>>)>,
    )
    where
        Mempool: Service<Request, Response = Response, Error = BoxError> + Clone + 'static,
    {
        let mut retried = HashSet::new();
        let mut finished = HashSet::new();
        let mut pending_receivers = Vec::new();

        for tx in transactions {
            let unmined = UnminedTx::from(tx);
            let unmined_id = unmined.id;
            let gossip = Gossip::Tx(unmined);
            let request = Request::Queue(vec![gossip]);

            if let Ok(Response::Queued(mut results)) = mempool.clone().oneshot(request).await {
                if let Some(queue_result) = results.pop() {
                    match queue_result {
                        Ok(rsp_rx) => pending_receivers.push((unmined_id, rsp_rx)),
                        Err(err) if !is_retryable_mempool_error(err.as_ref()) => {
                            finished.insert(unmined_id);
                        }
                        Err(_) => {}
                    }
                }
            }

            retried.insert(unmined_id);
        }

        (retried, finished, pending_receivers)
    }
}
