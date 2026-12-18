//! Syncer chain tip status.

use tokio::sync::watch;
use zebra_chain::chain_sync_status::ChainSyncStatus;

use super::{RecentSyncLengths, SyncDiagnostics};

#[cfg(any(test, feature = "proptest-impl"))]
pub mod mock;
#[cfg(test)]
mod tests;

/// A helper type to determine if the synchronizer has likely reached the chain tip.
///
/// This type can be used as a handle, so cloning it is cheap.
#[derive(Clone, Debug)]
pub struct SyncStatus {
    source: Source,
    always_close_to_tip: bool,
    diagnostics: watch::Receiver<SyncDiagnostics>,
}

/// What a [`SyncStatus`] gets its answer from.
#[derive(Clone, Debug)]
enum Source {
    /// The lengths of the latest answers to [`ChainSync`](crate::components::ChainSync).
    SyncLengths(watch::Receiver<Vec<usize>>),
    /// Whether the node is close to the tip, as
    /// [`BlockSync`](crate::components::block_sync::BlockSync) says.
    CloseToTip(watch::Receiver<bool>),
}

impl SyncStatus {
    /// The threshold that determines if the synchronization is at the chain
    /// tip.
    ///
    /// This is based on the fact that sync lengths are around 2-20 blocks long
    /// once Zebra reaches the tip.
    const MIN_DIST_FROM_TIP: usize = 20;

    /// Create an instance of [`SyncStatus`] for a specific network.
    ///
    /// The status is determined based on the latest counts of synchronized blocks, observed
    /// through `latest_sync_length`. If the network sets
    /// [`Network::always_close_to_tip`](zebra_chain::parameters::Network::always_close_to_tip),
    /// [`ChainSyncStatus::is_close_to_tip`] always returns `true`.
    pub fn new_for_network(
        network: &zebra_chain::parameters::Network,
    ) -> (Self, RecentSyncLengths) {
        let (recent_sync_lengths, latest_sync_length) = RecentSyncLengths::new();
        let status = SyncStatus {
            source: Source::SyncLengths(latest_sync_length),
            always_close_to_tip: network.always_close_to_tip(),
            diagnostics: watch::channel(SyncDiagnostics::default()).1,
        };

        (status, recent_sync_lengths)
    }

    /// Create an instance of [`SyncStatus`].
    ///
    /// The status is determined based on the latest counts of synchronized blocks, observed
    /// through `latest_sync_length`.
    pub fn new() -> (Self, RecentSyncLengths) {
        let (recent_sync_lengths, latest_sync_length) = RecentSyncLengths::new();
        let status = SyncStatus {
            source: Source::SyncLengths(latest_sync_length),
            always_close_to_tip: false,
            diagnostics: watch::channel(SyncDiagnostics::default()).1,
        };

        (status, recent_sync_lengths)
    }

    /// Create an instance of [`SyncStatus`] for a syncer on `network` that publishes whether the
    /// node is close to the tip, and the syncer state that explains a stall.
    ///
    /// If the network sets
    /// [`Network::always_close_to_tip`](zebra_chain::parameters::Network::always_close_to_tip),
    /// [`ChainSyncStatus::is_close_to_tip`] always returns `true`.
    pub(crate) fn from_syncer(
        network: &zebra_chain::parameters::Network,
        close_to_tip: watch::Receiver<bool>,
        diagnostics: watch::Receiver<SyncDiagnostics>,
    ) -> Self {
        Self {
            source: Source::CloseToTip(close_to_tip),
            always_close_to_tip: network.always_close_to_tip(),
            diagnostics,
        }
    }

    /// Reports the syncer state published on `diagnostics`.
    pub(super) fn with_diagnostics(self, diagnostics: watch::Receiver<SyncDiagnostics>) -> Self {
        Self {
            diagnostics,
            ..self
        }
    }

    /// Returns the syncer state that explains a sync stall.
    pub(crate) fn diagnostics(&self) -> SyncDiagnostics {
        self.diagnostics.borrow().clone()
    }

    /// Wait until the synchronization is likely close to the tip.
    ///
    /// Returns an error if communication with the synchronizer is lost.
    pub async fn wait_until_close_to_tip(&mut self) -> Result<(), watch::error::RecvError> {
        while !self.is_close_to_tip() {
            match &mut self.source {
                Source::SyncLengths(sync_lengths) => sync_lengths.changed().await?,
                Source::CloseToTip(close_to_tip) => close_to_tip.changed().await?,
            }
        }

        Ok(())
    }
}

impl ChainSyncStatus for SyncStatus {
    /// Check if the synchronization is likely close to the chain tip.
    fn is_close_to_tip(&self) -> bool {
        if self.always_close_to_tip {
            return true;
        }

        let sync_lengths = match &self.source {
            Source::SyncLengths(sync_lengths) => sync_lengths.borrow(),
            Source::CloseToTip(close_to_tip) => return *close_to_tip.borrow(),
        };

        // Return early if sync_lengths is empty.
        if sync_lengths.is_empty() {
            return false;
        }

        // Compute the sum of the `sync_lengths`.
        // The sum is computed by saturating addition in order to avoid overflowing.
        let sum = sync_lengths
            .iter()
            .fold(0usize, |sum, rhs| sum.saturating_add(*rhs));

        // Compute the average sync length.
        // This value effectively represents a simple moving average.
        let avg = sum / sync_lengths.len();

        // The synchronization process is close to the chain tip once the
        // average sync length falls below the threshold.
        avg < Self::MIN_DIST_FROM_TIP
    }
}
