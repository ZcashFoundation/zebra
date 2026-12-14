//! Watches for chain tip height updates to determine the minimum supported peer protocol version.

use std::{cmp::max, fmt};

use zebra_chain::{
    chain_tip::ChainTip,
    parameters::{Network, NetworkUpgrade},
    transaction::{Transaction, TxVersion},
};

use crate::protocol::external::types::Version;

#[cfg(any(test, feature = "proptest-impl"))]
mod tests;

/// A helper type to monitor the chain tip in order to determine the minimum peer protocol version
/// that is currently supported.
#[derive(Clone)]
pub struct MinimumPeerVersion<C> {
    network: Network,
    chain_tip: C,
    current_minimum: Version,
}

impl<C> fmt::Debug for MinimumPeerVersion<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // skip the chain tip to avoid locking issues
        f.debug_struct(std::any::type_name::<MinimumPeerVersion<C>>())
            .field("network", &self.network)
            .field("current_minimum", &self.current_minimum)
            .finish()
    }
}

impl<C> MinimumPeerVersion<C>
where
    C: ChainTip,
{
    /// Create a new [`MinimumPeerVersion`] to track the minimum supported peer protocol version
    /// for the current `chain_tip` on the `network`.
    pub fn new(chain_tip: C, network: &Network) -> Self {
        MinimumPeerVersion {
            network: network.clone(),
            chain_tip,
            current_minimum: Version::min_remote_for_height(network, None),
        }
    }

    /// Retrieve the current minimum supported peer protocol version.
    pub fn current(&mut self) -> Version {
        self.current_minimum =
            Version::min_remote_for_height(&self.network, self.chain_tip.best_tip_height());
        self.current_minimum
    }

    /// Retrieve the minimum peer protocol version required for unmined transactions targeting the
    /// next block after the current chain tip.
    ///
    /// At `activation_height - 1`, the mempool resets and verifies transactions against the next
    /// block's network upgrade while [`Self::current`] still permits peers on the active upgrade.
    pub fn next_block(&self) -> Version {
        let next_height = self
            .chain_tip
            .best_tip_height()
            .map(|height| height.next().unwrap_or(height));

        Version::min_remote_for_height(&self.network, next_height)
    }

    /// Retrieve the minimum peer protocol version required to relay `transaction`.
    ///
    /// Combines [`Self::next_block`] with the minimum protocol version specified for the
    /// transaction's wire format and consensus branch ID.
    pub fn for_transaction(&self, transaction: &Transaction) -> Version {
        let format_upgrade = match transaction.tx_version() {
            TxVersion::V7 => Some(NetworkUpgrade::Nu8),
            TxVersion::V6 => Some(NetworkUpgrade::Nu7),
            TxVersion::V5 => Some(NetworkUpgrade::Nu5),
            _ => None,
        };
        let tx_minimum = transaction
            .network_upgrade()
            .into_iter()
            .chain(format_upgrade)
            .map(|upgrade| Version::min_specified_for_upgrade(&self.network, upgrade))
            .max();

        match tx_minimum {
            Some(tx_minimum) => max(self.next_block(), tx_minimum),
            None => self.next_block(),
        }
    }

    /// Returns a reference to the underlying chain tip.
    pub fn chain_tip(&self) -> &C {
        &self.chain_tip
    }
}
