//! Fixed test vectors for peer port validation and preferences.

use std::net::SocketAddr;

use zebra_chain::parameters::{testnet, Network};

use super::super::*;

/// The RPC ports that `zcashd` and Zebra's documentation use on Mainnet and Testnet.
const RPC_PORTS: [u16; 2] = [8232, 18232];

/// A port that no Zcash network or rejected coin uses.
const OTHER_PORT: u16 = 9000;

/// The error for a peer on an RPC port.
const RPC_PORT_ERROR: &str = "invalid peer port: port is a Zcash RPC port, not a peer-to-peer port";

/// Returns a peer address on `port`.
fn peer_addr(port: u16) -> SocketAddr {
    SocketAddr::from(([203, 0, 113, 1], port))
}

/// Returns a configured testnet that is not the default public Testnet or Regtest.
fn configured_testnet() -> Network {
    testnet::Parameters::build()
        .with_network_name("ConfiguredTestnet")
        .expect("the network name is valid and not reserved")
        .to_network()
        .expect("the default Testnet parameters with a new name are valid")
}

/// Returns Regtest and a configured testnet, the test networks that accept peers on either
/// public network's peer-to-peer port.
fn private_test_networks() -> [Network; 2] {
    [
        Network::new_regtest(Default::default()),
        configured_testnet(),
    ]
}

/// A peer on the configured network's peer-to-peer port is preferred over a peer on another
/// valid port.
#[test]
fn own_network_p2p_port_is_preferred() {
    let _init_guard = zebra_test::init();

    let [regtest, configured_testnet] = private_test_networks();

    for network in [
        Network::Mainnet,
        Network::new_default_testnet(),
        regtest,
        configured_testnet,
    ] {
        let port = network.default_port();

        let own_port = PeerPreference::new(peer_addr(port), network.clone())
            .unwrap_or_else(|error| panic!("{network} peers on port {port} are valid: {error}"));
        let other_port = PeerPreference::new(peer_addr(OTHER_PORT), network.clone())
            .unwrap_or_else(|error| {
                panic!("{network} peers on port {OTHER_PORT} are valid: {error}")
            });

        assert!(
            own_port.canonical_port.is_preferred(),
            "{network} peers on port {port} should be preferred",
        );
        assert!(
            !other_port.canonical_port.is_preferred(),
            "{network} peers on port {OTHER_PORT} should not be preferred",
        );
        assert!(
            own_port < other_port,
            "{network} should connect to peers on port {port} first",
        );
    }
}

/// Without a configured network, peers on either network's peer-to-peer port are preferred.
///
/// The address book sorts peers this way, after rejecting the other public network's port.
#[test]
fn p2p_ports_are_preferred_without_a_network() {
    let _init_guard = zebra_test::init();

    for port in [
        Network::Mainnet.default_port(),
        Network::new_default_testnet().default_port(),
    ] {
        let preference = PeerPreference::new(peer_addr(port), None)
            .unwrap_or_else(|error| panic!("peers on port {port} are valid: {error}"));

        assert!(
            preference.canonical_port.is_preferred(),
            "peers on port {port} should be preferred",
        );
    }
}

/// On Mainnet and the default Testnet, a peer on the other public network's peer-to-peer port
/// is rejected, with an error that names both networks.
#[test]
fn other_public_network_p2p_port_is_rejected() {
    let _init_guard = zebra_test::init();

    let mainnet = Network::Mainnet;
    let testnet = Network::new_default_testnet();

    for (network, port, expected_error) in [
        (
            mainnet.clone(),
            testnet.default_port(),
            "invalid peer port: port is for Testnet, but this node is configured for Mainnet",
        ),
        (
            testnet,
            mainnet.default_port(),
            "invalid peer port: port is for Mainnet, but this node is configured for Testnet",
        ),
    ] {
        let addr = peer_addr(port);

        assert_eq!(
            address_is_valid_for_inbound_listeners(addr, network.clone()),
            Err(expected_error),
            "{network} listeners on port {port} should be rejected",
        );
        assert_eq!(
            address_is_valid_for_outbound_connections(addr.into(), network.clone()),
            Err(expected_error),
            "{network} peers on port {port} should be rejected",
        );
        assert_eq!(
            PeerPreference::new(addr, network.clone()),
            Err(expected_error),
            "{network} peers on port {port} should not get a preference",
        );
    }
}

/// Regtest and configured testnets accept peers and listeners on both public networks'
/// peer-to-peer ports, and prefer peers on them, because private test networks can use any port.
#[test]
fn private_test_networks_accept_both_p2p_ports() {
    let _init_guard = zebra_test::init();

    for network in private_test_networks() {
        for port in [
            Network::Mainnet.default_port(),
            Network::new_default_testnet().default_port(),
        ] {
            let addr = peer_addr(port);

            assert_eq!(
                address_is_valid_for_inbound_listeners(addr, network.clone()),
                Ok(()),
                "{network} listeners on port {port} should be accepted",
            );
            assert_eq!(
                address_is_valid_for_outbound_connections(addr.into(), network.clone()),
                Ok(()),
                "{network} peers on port {port} should be accepted",
            );

            let preference = PeerPreference::new(addr, network.clone()).unwrap_or_else(|error| {
                panic!("{network} peers on port {port} are valid: {error}")
            });
            assert!(
                preference.canonical_port.is_preferred(),
                "{network} peers on port {port} should be preferred",
            );
        }
    }
}

/// Peers on the RPC ports are rejected on every network, because no Zcash network uses those
/// ports for peer-to-peer connections.
#[test]
fn rpc_ports_are_rejected() {
    let _init_guard = zebra_test::init();

    let [regtest, configured_testnet] = private_test_networks();

    for network in [
        Some(Network::Mainnet),
        Some(Network::new_default_testnet()),
        Some(regtest),
        Some(configured_testnet),
        None,
    ] {
        for port in RPC_PORTS {
            let addr = peer_addr(port);

            assert_eq!(
                address_is_valid_for_inbound_listeners(addr, network.clone()),
                Err(RPC_PORT_ERROR),
                "{network:?} listeners on RPC port {port} should be rejected",
            );
            assert_eq!(
                address_is_valid_for_outbound_connections(addr.into(), network.clone()),
                Err(RPC_PORT_ERROR),
                "{network:?} peers on RPC port {port} should be rejected",
            );
            assert_eq!(
                PeerPreference::new(addr, network.clone()),
                Err(RPC_PORT_ERROR),
                "{network:?} peers on RPC port {port} should not get a preference",
            );
        }
    }
}
