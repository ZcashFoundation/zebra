//! Pending [`transparent::CreatedOutput`] tracker for [`AwaitOutput` requests](zebra_node_services::mempool::Request::AwaitOutput).

use std::{collections::HashMap, future::Future};

use tokio::sync::broadcast;

use tower::BoxError;
use zebra_chain::{transaction, transparent};
use zebra_consensus::error::TransactionError;

use zebra_node_services::mempool::Response;

/// Pending [`transparent::CreatedOutput`] tracker for handling the mempool's
/// [`AwaitOutput` requests](zebra_node_services::mempool::Request::AwaitOutput).
#[derive(Debug, Default)]
pub struct PendingOutputs(
    HashMap<transparent::OutPoint, broadcast::Sender<transparent::CreatedOutput>>,
);

impl PendingOutputs {
    /// Returns a future that will resolve to the `transparent::CreatedOutput` pointed
    /// to by the given `transparent::OutPoint` when it is available.
    pub fn queue(
        &mut self,
        outpoint: transparent::OutPoint,
    ) -> impl Future<Output = Result<Response, BoxError>> {
        let mut receiver = self
            .0
            .entry(outpoint)
            .or_insert_with(|| {
                let (sender, _) = broadcast::channel(1);
                sender
            })
            .subscribe();

        async move {
            receiver
                .recv()
                .await
                .map(Response::UnspentOutput)
                .map_err(|_| BoxError::from(TransactionError::TransparentInputNotFound))
        }
    }

    /// Returns `true` if there are no queued output requests.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Fail all pending output requests waiting on outputs of `tx_id`.
    pub fn cancel(&mut self, tx_id: &transaction::Hash) {
        if !self.0.is_empty() {
            self.0.retain(|outpoint, _| &outpoint.hash != tx_id);
        }
    }

    /// Notify all requests waiting for the [`transparent::CreatedOutput`] pointed to by
    /// the given [`transparent::OutPoint`] that the [`transparent::CreatedOutput`] has
    /// arrived.
    #[inline]
    pub fn respond(
        &mut self,
        outpoint: &transparent::OutPoint,
        output: transparent::CreatedOutput,
    ) {
        if let Some(sender) = self.0.remove(outpoint) {
            // Adding the outpoint as a field lets us cross-reference
            // with the trace of the verification that made the request.
            tracing::trace!(?outpoint, "found pending mempool output");
            let _ = sender.send(output);
        }
    }

    /// Scan the set of waiting Output requests for channels where all receivers
    /// have been dropped and remove the corresponding sender.
    pub fn prune(&mut self) {
        self.0.retain(|_, chan| chan.receiver_count() > 0);
    }

    /// Returns the retained channel count for cancellation-accounting tests.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    /// Clears the inner [`HashMap`] of queued pending output requests.
    pub fn clear(&mut self) {
        self.0.clear();
    }
}
