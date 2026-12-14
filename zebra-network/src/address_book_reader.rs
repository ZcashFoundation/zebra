//! A cheap, cloneable reader of the full address book.

use std::{fmt, net::SocketAddr, sync::Arc, time::Duration};

use chrono::{DateTime, TimeDelta, Utc};
use thiserror::Error;
use tokio::{
    sync::{
        mpsc::{self, error::TrySendError},
        watch,
    },
    task::JoinHandle,
    time::{timeout, Instant},
};
use tower::{Service, ServiceExt};
use tracing::Instrument;

use zebra_chain::{parameters::Network, serialization::DateTime32};

use crate::{
    address_book_updater::{AddressBookRequest, AddressBookResponse},
    meta_addr::MetaAddr,
    AddressBook, BoxError,
};

#[cfg(test)]
mod tests;

/// The maximum age of a snapshot that a read returns without a refresh.
const MAX_SNAPSHOT_AGE: Duration = Duration::from_secs(30);

/// The maximum time for a refresh request, and for a read waiting on a refresh.
///
/// The RPC server has no timeout of its own, and the request can queue behind gossip batches.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(5);

/// The result of the latest refresh.
type RefreshResult = Result<Arc<AddressBookSnapshot>, ReadError>;

/// Why an [`AddressBookReader`] could not return a snapshot.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
enum ReadError {
    /// No refresh has finished yet. Reads wait for the next refresh instead of returning it.
    #[error("the address book has not been read yet")]
    NotRead,

    #[error("the address book updater did not answer within {REFRESH_TIMEOUT:?}")]
    TimedOut,

    #[error("the address book updater failed: {0}")]
    Failed(String),

    /// The refresher has stopped, because the network has shut down.
    #[error("the address book refresher has stopped")]
    Stopped,
}

/// A cheap, cloneable handle that reads every entry of the address book.
///
/// Readers share one [`AddressBookSnapshot`], which is at most 30 seconds old when a read
/// returns it. A read of an older one asks a single refresher task for a new one, and waits up to
/// 5 seconds for it. So while refreshes succeed, the address book updater gets at most one request
/// every 30 seconds, however many readers there are. After a failed or timed-out refresh, the
/// next read tries again. Nothing is read until the first call.
///
/// The refresher stops when the network shuts down, or when every reader has been dropped.
/// Reads that need a refresh after that fail at once.
#[derive(Clone, Debug)]
pub struct AddressBookReader {
    /// The result of the latest refresh, published by the refresher.
    result_rx: watch::Receiver<RefreshResult>,

    /// Asks the refresher for a new snapshot. Its capacity is 1, so when it is full, a refresh is
    /// already queued.
    refresh_tx: mpsc::Sender<()>,

    /// The network of the address book.
    network: Network,

    /// The address of the local listener, which [`AddressBookReader::gossiped`] adds.
    listen_addr: SocketAddr,
}

/// A snapshot of every address book entry.
///
/// Its `Debug` output only has counts, so peer addresses and user agents stay out of the logs.
pub struct AddressBookSnapshot {
    /// The entries, sorted by address, which keeps the reconnection order private.
    entries: Vec<MetaAddr>,

    /// When the snapshot was taken, for the age check. Tests that pause the clock can advance it.
    refreshed_at: Instant,

    /// The monotonic and wall clocks, sampled together when the snapshot was taken.
    taken_at: (std::time::Instant, DateTime<Utc>),
}

impl AddressBookSnapshot {
    /// Returns a snapshot of `entries`, taken now.
    fn new(mut entries: Vec<MetaAddr>) -> Self {
        entries.sort_unstable_by_key(|entry| entry.addr);

        Self {
            entries,
            refreshed_at: Instant::now(),
            taken_at: (std::time::Instant::now(), Utc::now()),
        }
    }

    /// Returns every address book entry, unsanitized and sorted by address.
    pub fn entries(&self) -> &[MetaAddr] {
        &self.entries
    }

    /// Converts a monotonic `instant` from an entry, like [`MetaAddr::last_attempt`], to a wall
    /// clock time, using the clocks sampled with the snapshot.
    ///
    /// An `instant` after the snapshot was taken converts to the snapshot's wall clock time.
    pub fn wall_time(&self, instant: std::time::Instant) -> DateTime<Utc> {
        let (taken_at_instant, taken_at_wall) = self.taken_at;

        TimeDelta::from_std(taken_at_instant.saturating_duration_since(instant))
            .ok()
            .and_then(|elapsed| taken_at_wall.checked_sub_signed(elapsed))
            .unwrap_or(DateTime::<Utc>::MIN_UTC)
    }
}

impl fmt::Debug for AddressBookSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AddressBookSnapshot")
            .field("entries", &self.entries.len())
            .field("age", &self.refreshed_at.elapsed())
            .finish_non_exhaustive()
    }
}

/// Returns the snapshot in `result` if it is recent enough to return without a refresh.
fn fresh_snapshot(result: &RefreshResult) -> Option<Arc<AddressBookSnapshot>> {
    result
        .as_ref()
        .ok()
        .filter(|snapshot| snapshot.refreshed_at.elapsed() < MAX_SNAPSHOT_AGE)
        .cloned()
}

impl AddressBookReader {
    /// Spawns a refresher task that reads `service`, and returns a reader and the task's handle.
    ///
    /// `listen_addr` is the actual address of the local listener on `network`.
    pub(crate) fn spawn<S>(
        service: S,
        network: Network,
        listen_addr: SocketAddr,
    ) -> (AddressBookReader, JoinHandle<()>)
    where
        S: Service<AddressBookRequest, Response = AddressBookResponse, Error = BoxError>
            + Clone
            + Send
            + 'static,
        S::Future: Send + 'static,
    {
        let (refresh_tx, mut refresh_rx) = mpsc::channel(1);
        let (result_tx, result_rx) = watch::channel(Err(ReadError::NotRead));

        let refresher = async move {
            while refresh_rx.recv().await.is_some() {
                // Reads that asked while the last refresh ran get its result.
                if fresh_snapshot(&result_tx.borrow()).is_some() {
                    continue;
                }

                let request = service.clone().oneshot(AddressBookRequest::FullBook);
                let result = match timeout(REFRESH_TIMEOUT, request).await {
                    // Sorts the entries outside the address book lock.
                    Ok(Ok(AddressBookResponse::Peers(entries))) => {
                        Ok(Arc::new(AddressBookSnapshot::new(entries)))
                    }
                    Ok(Ok(_)) => Err(ReadError::Failed("unexpected response".to_owned())),
                    Ok(Err(error)) => Err(ReadError::Failed(error.to_string())),
                    Err(_) => Err(ReadError::TimedOut),
                };

                match &result {
                    Ok(snapshot) => trace!(?snapshot, "refreshed the address book snapshot"),
                    Err(error) => debug!(%error, "failed to refresh the address book snapshot"),
                }

                // Wakes every waiting read, even when none is waiting, unlike `send`, and drops
                // the previous snapshot.
                let _previous_result = result_tx.send_replace(result);
            }

            debug!("every address book reader was dropped, stopping the address book refresher");
        };

        let reader = AddressBookReader {
            result_rx,
            refresh_tx,
            network,
            listen_addr,
        };

        (reader, tokio::spawn(refresher.in_current_span()))
    }

    /// Returns a reader of an address book that holds `entries`, for tests.
    #[cfg(any(test, feature = "proptest-impl"))]
    pub fn from_entries(entries: Vec<MetaAddr>, network: Network, listen_addr: SocketAddr) -> Self {
        let service = tower::service_fn(move |_| {
            futures::future::ready(Ok::<_, BoxError>(AddressBookResponse::Peers(
                entries.clone(),
            )))
        });

        Self::spawn(service, network, listen_addr).0
    }

    /// Returns a snapshot of every address book entry, at most 30 seconds old.
    ///
    /// Returns an error if the refresh fails or times out, or if a refresh is needed after the
    /// refresher has stopped.
    pub async fn full_book(&self) -> Result<Arc<AddressBookSnapshot>, BoxError> {
        // Each read tracks the results it has seen with its own receiver.
        let mut result_rx = self.result_rx.clone();

        let fresh = fresh_snapshot(&result_rx.borrow_and_update());
        if let Some(snapshot) = fresh {
            return Ok(snapshot);
        }

        // A full channel means that a refresh is already queued, and this read gets its result.
        if let Err(TrySendError::Closed(())) = self.refresh_tx.try_send(()) {
            return Err(ReadError::Stopped.into());
        }

        let result = match timeout(REFRESH_TIMEOUT, result_rx.changed()).await {
            Ok(Ok(())) => result_rx.borrow_and_update().clone(),
            Ok(Err(_)) => Err(ReadError::Stopped),
            Err(_) => Err(ReadError::TimedOut),
        };

        Ok(result?)
    }

    /// Returns the addresses that this node gossips, selected at `now` as
    /// [`AddressBook::sanitized`] selects them, from a snapshot at most 30 seconds old.
    ///
    /// This is the whole pool that `GetAddr` answers are drawn from: the active entries and the
    /// local listener, sanitized, in random order, without the entries that inbound connections
    /// created.
    ///
    /// Returns an error if [`AddressBookReader::full_book`] fails, or if `now` does not fit in a
    /// [`DateTime32`].
    pub async fn gossiped(&self, now: DateTime<Utc>) -> Result<Vec<MetaAddr>, BoxError> {
        let local_listener = MetaAddr::new_local_listener_change(self.listen_addr)
            .local_listener_into_new_meta_addr(DateTime32::try_from(now)?);
        let entries = self
            .full_book()
            .await?
            .entries()
            .iter()
            .map(|entry| (entry.addr, entry.clone()))
            .collect();

        Ok(AddressBook::sanitized_for_gossip(
            entries,
            local_listener,
            &self.network,
            now,
        ))
    }
}
