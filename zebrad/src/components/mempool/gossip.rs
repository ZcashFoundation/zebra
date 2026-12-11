//! A task that gossips any [`zebra_chain::transaction::UnminedTxId`] that enters the mempool to peers.
//!
//! This module is just a function [`gossip_mempool_transaction_id`] that waits for mempool
//! insertion events received in a channel and broadcasts the transactions to peers.

use std::collections::HashSet;

use tokio::sync::broadcast::{
    self,
    error::{RecvError, TryRecvError},
};
use tower::{timeout::Timeout, Service, ServiceExt};

use zebra_chain::transaction::UnminedTxId;
use zebra_network::MAX_TX_INV_IN_SENT_MESSAGE;

use zebra_network as zn;
use zebra_node_services::mempool::{MempoolChange, MempoolChangeKind};

use crate::{
    components::sync::{PEER_GOSSIP_DELAY, TIPS_RESPONSE_TIMEOUT},
    BoxError,
};

#[cfg(test)]
mod tests;

/// The maximum number of channel messages we will combine into a single peer broadcast.
pub const MAX_CHANGES_BEFORE_SEND: usize = 10;

/// The capacity of the [`MempoolChange`] broadcast channel.
///
/// Sized well above [`MAX_CHANGES_BEFORE_SEND`] so bursts of invalidation or mined events between
/// task wakes cannot lag subscribers before they drain the channel.
pub(crate) const CHANNEL_CAPACITY: usize = 128;

/// Applies a [`MempoolChange`] to the unadvertised transaction set.
///
/// Newly added transactions are queued up to `max_tx_inv_in_message`, while transactions that are
/// invalidated or mined before the next gossip broadcast are removed so they are not advertised.
fn apply_mempool_change(
    pending_txs: &mut HashSet<UnminedTxId>,
    combined_changes: &mut usize,
    mempool_change: MempoolChange,
    max_tx_inv_in_message: usize,
) {
    match mempool_change.kind() {
        MempoolChangeKind::Added => {
            *combined_changes += 1;
            let remaining = max_tx_inv_in_message.saturating_sub(pending_txs.len());
            if remaining > 0 {
                pending_txs.extend(mempool_change.into_tx_ids().into_iter().take(remaining));
            }
        }
        MempoolChangeKind::Invalidated | MempoolChangeKind::Mined => {
            for tx_id in mempool_change.tx_ids() {
                pending_txs.remove(tx_id);
            }
        }
    }
}

/// Runs continuously, gossiping new [`UnminedTxId`] to peers.
///
/// Broadcasts any new [`UnminedTxId`]s that
/// are stored in the mempool to multiple ready peers.
pub async fn gossip_mempool_transaction_id<ZN>(
    mut receiver: broadcast::Receiver<MempoolChange>,
    broadcast_network: ZN,
) -> Result<(), BoxError>
where
    ZN: Service<zn::Request, Response = zn::Response, Error = BoxError> + Send + Clone + 'static,
    ZN::Future: Send,
{
    let max_tx_inv_in_message: usize = MAX_TX_INV_IN_SENT_MESSAGE
        .try_into()
        .expect("constant fits in usize");

    info!("initializing transaction gossip task");

    // use the same timeout as tips requests,
    // so broadcasts don't delay the syncer too long
    let mut broadcast_network = Timeout::new(broadcast_network, TIPS_RESPONSE_TIMEOUT);

    let mut pending_txs = HashSet::new();
    let mut combined_changes = 0;

    loop {
        // once we get new data in the channel, broadcast to peers
        //
        // the mempool automatically combines some transaction IDs that arrive close together,
        // and this task also combines the changes that are in the channel before sending
        while pending_txs.is_empty() {
            combined_changes = 0;
            match receiver.recv().await {
                Ok(mempool_change) => apply_mempool_change(
                    &mut pending_txs,
                    &mut combined_changes,
                    mempool_change,
                    max_tx_inv_in_message,
                ),
                Err(RecvError::Lagged(skip_count)) => info!(
                    ?skip_count,
                    "dropped transactions before gossiping due to heavy mempool or network load"
                ),
                Err(closed @ RecvError::Closed) => Err(closed)?,
            }
        }

        // also combine transaction IDs that arrived shortly after this one,
        // but limit the number of changes and the number of transaction IDs
        // (the network layer handles the actual limits, this just makes sure the loop terminates)
        //
        // TODO: If some amount of time passes (300ms?) before reaching MAX_CHANGES_BEFORE_SEND or
        //       max_tx_inv_in_message, flush messages anyway.
        for _ in 0..CHANNEL_CAPACITY {
            if combined_changes > MAX_CHANGES_BEFORE_SEND
                || pending_txs.len() >= max_tx_inv_in_message
            {
                break;
            }

            match receiver.try_recv() {
                Ok(mempool_change) => apply_mempool_change(
                    &mut pending_txs,
                    &mut combined_changes,
                    mempool_change,
                    max_tx_inv_in_message,
                ),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Lagged(skip_count)) => info!(
                    ?skip_count,
                    "dropped transactions before gossiping due to heavy mempool or network load"
                ),
                Err(closed @ TryRecvError::Closed) => Err(closed)?,
            }
        }

        if pending_txs.is_empty() {
            continue;
        }

        let txs = std::mem::take(&mut pending_txs);
        let changes_in_batch = std::mem::replace(&mut combined_changes, 0);
        let txs_len = txs.len();
        // Zebra is the originator of this advertisement, so no peer source.
        let request = zn::Request::AdvertiseTransactionIds(txs, None);

        info!(%request, changes = %changes_in_batch, "sending mempool transaction broadcast");
        debug!(
            ?request,
            changes = ?changes_in_batch,
            "full list of mempool transactions in broadcast"
        );

        // broadcast requests don't return errors, and we'd just want to ignore them anyway
        let _ = broadcast_network.ready().await?.call(request).await;

        metrics::counter!("mempool.gossiped.transactions.total").increment(txs_len as u64);

        // wait for at least the network timeout between gossips, while continuing to drain
        // the broadcast channel so bursts of invalidation or mined events cannot lag this
        // receiver and overwrite unadvertised additions.
        //
        // in practice, transactions arrive every 1-20 seconds,
        // so waiting 6 seconds can delay transaction propagation, in order to reduce peer load
        let delay = tokio::time::sleep(PEER_GOSSIP_DELAY);
        tokio::pin!(delay);
        loop {
            tokio::select! {
                biased;
                () = &mut delay => break,
                recv_result = receiver.recv() => match recv_result {
                    Ok(mempool_change) => apply_mempool_change(
                        &mut pending_txs,
                        &mut combined_changes,
                        mempool_change,
                        max_tx_inv_in_message,
                    ),
                    Err(RecvError::Lagged(skip_count)) => info!(
                        ?skip_count,
                        "dropped transactions before gossiping due to heavy mempool or network load"
                    ),
                    Err(closed @ RecvError::Closed) => Err(closed)?,
                },
            }
        }
    }
}
