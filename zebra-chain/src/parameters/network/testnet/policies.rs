//! Local network peer and sync policies for Testnet and Regtest parameters.

use std::time::Duration;

use super::{Network, Parameters};

/// The sync restart delay on Regtest.
///
/// Downstream nodes pick up newly mined blocks quickly, for example after `generate(N)` in
/// integration tests. The default delay exceeds the typical `sync_all` timeout of 60 seconds.
const REGTEST_SYNC_RESTART_DELAY: Duration = Duration::from_secs(2);

/// Node peer-selection and sync-timing policies attached to a network's parameters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct NodePolicies {
    local_initial_peers_only: bool,
    broadcast_to_all_peers: bool,
    always_close_to_tip: bool,
    sync_restart_delay: Option<Duration>,
}

impl NodePolicies {
    /// Returns the local-network node policies used by Regtest.
    pub(super) const fn regtest() -> Self {
        Self {
            local_initial_peers_only: true,
            broadcast_to_all_peers: true,
            always_close_to_tip: true,
            sync_restart_delay: Some(REGTEST_SYNC_RESTART_DELAY),
        }
    }
}

impl Parameters {
    /// Returns true if initial and re-added seed peers are filtered to localhost and the disk peer
    /// cache is skipped.
    ///
    /// When true, the node ignores the default DNS seeders, filters configured initial peers to
    /// localhost addresses, and skips loading the peer cache from disk. This does not restrict
    /// peer addresses learned through ordinary peer discovery. True on Regtest, and false on other
    /// networks.
    pub fn local_initial_peers_only(&self) -> bool {
        self.node_policies.local_initial_peers_only
    }

    /// Returns true if the node should broadcast gossiped blocks and transactions to every
    /// ready peer, rather than to a third of them.
    ///
    /// True on Regtest, where networks are small, and false on other networks.
    pub fn broadcast_to_all_peers(&self) -> bool {
        self.node_policies.broadcast_to_all_peers
    }

    /// Returns true if the node should always report that its syncer is close to the chain tip.
    ///
    /// True on Regtest, where nodes mine their own blocks, and false on other networks.
    pub fn always_close_to_tip(&self) -> bool {
        self.node_policies.always_close_to_tip
    }

    /// Returns the delay between syncer restarts on this network, if it overrides the
    /// node's default delay.
    ///
    /// Regtest uses a short delay so blocks propagate quickly between local nodes.
    /// Other networks return `None`.
    pub fn sync_restart_delay(&self) -> Option<Duration> {
        self.node_policies.sync_restart_delay
    }
}

impl Network {
    /// Returns true if initial and re-added seed peers are filtered to localhost and the disk peer
    /// cache is skipped, see [`Parameters::local_initial_peers_only`]. Always false on Mainnet.
    pub fn local_initial_peers_only(&self) -> bool {
        matches!(self, Self::Testnet(params) if params.local_initial_peers_only())
    }

    /// Returns true if the node should broadcast to every ready peer,
    /// see [`Parameters::broadcast_to_all_peers`]. Always false on Mainnet.
    pub fn broadcast_to_all_peers(&self) -> bool {
        matches!(self, Self::Testnet(params) if params.broadcast_to_all_peers())
    }

    /// Returns true if the node should always report that it is close to the chain tip,
    /// see [`Parameters::always_close_to_tip`]. Always false on Mainnet.
    pub fn always_close_to_tip(&self) -> bool {
        matches!(self, Self::Testnet(params) if params.always_close_to_tip())
    }

    /// Returns this network's sync restart delay override,
    /// see [`Parameters::sync_restart_delay`]. Always `None` on Mainnet.
    pub fn sync_restart_delay(&self) -> Option<Duration> {
        match self {
            Self::Mainnet => None,
            Self::Testnet(params) => params.sync_restart_delay(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::parameters::{test_networks, testnet, Network};

    /// Check that only Regtest uses the local test network peer and sync policies.
    #[test]
    fn check_node_policies() {
        let configured_testnet = testnet::Parameters::build()
            .with_network_name("ConfiguredTestnet")
            .expect("valid network name")
            .to_network()
            .expect("valid configured Testnet");

        for network in test_networks::public()
            .into_iter()
            .chain(std::iter::once(configured_testnet))
        {
            assert!(!network.local_initial_peers_only(), "{network:?}");
            assert!(!network.broadcast_to_all_peers(), "{network:?}");
            assert!(!network.always_close_to_tip(), "{network:?}");
            assert_eq!(network.sync_restart_delay(), None, "{network:?}");
        }

        let regtest = Network::new_regtest(Default::default());
        assert!(regtest.local_initial_peers_only());
        assert!(regtest.broadcast_to_all_peers());
        assert!(regtest.always_close_to_tip());
        assert_eq!(regtest.sync_restart_delay(), Some(Duration::from_secs(2)));
    }
}
