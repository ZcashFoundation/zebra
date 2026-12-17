//! Network protocol version boundary tests.

use zebra_chain::parameters::test_networks;

use super::*;

#[test]
fn version_metric_labels_only_include_known_versions() {
    let mut known = std::collections::BTreeSet::from([CURRENT_NETWORK_PROTOCOL_VERSION]);
    for network in test_networks::all_kinds() {
        for upgrade in NetworkUpgrade::iter() {
            #[cfg(zcash_unstable = "zfuture")]
            if upgrade == ZFuture {
                continue;
            }

            known.insert(Version::min_specified_for_upgrade(&network, upgrade));
        }
    }

    for version in &known {
        assert_eq!(version.metric_label(), version.to_string());
    }

    let lowest = known.first().expect("Zebra defines protocol versions").0;
    let highest = known.last().expect("Zebra defines protocol versions").0;
    for raw_version in (lowest - 1)..=(highest + 1) {
        let version = Version(raw_version);
        if !known.contains(&version) {
            assert_eq!(version.metric_label(), "other");
        }
    }

    for version in [Version(0), Version(u32::MAX)] {
        assert_eq!(version.metric_label(), "other");
    }
}

#[test]
fn version_extremes_mainnet() {
    version_extremes(&Mainnet)
}

#[test]
fn version_extremes_testnet() {
    version_extremes(&Network::new_default_testnet())
}

#[test]
fn nu7_peer_versions_support_public_and_configured_activation() {
    use zebra_chain::parameters::{test_networks, testnet::ConfiguredActivationHeights};

    let activation_height = block::Height(10);
    let regtest = test_networks::with_activations(ConfiguredActivationHeights {
        nu7: Some(activation_height.0),
        ..Default::default()
    });

    for (network, minimum) in [
        (Mainnet, Version(170_190)),
        (Network::new_default_testnet(), Version(170_180)),
        (regtest.clone(), Version(170_180)),
    ] {
        assert_eq!(Version::min_specified_for_upgrade(&network, Nu7), minimum);
    }

    assert_eq!(NetworkUpgrade::current(&regtest, activation_height), Nu7);
    assert_eq!(
        Version::min_remote_for_height(&regtest, activation_height),
        Version(170_180),
    );
    assert!(
        Version::min_remote_for_height(&regtest, block::Height(activation_height.0 - 1))
            < Version(170_180)
    );

    let testnet = Network::new_default_testnet();
    let activation = block::Height(4_465_026);
    assert_eq!(
        Version::min_remote_for_height(&testnet, activation.previous().unwrap()),
        Version(170_160),
    );
    assert_eq!(
        Version::min_remote_for_height(&testnet, activation),
        Version(170_180),
    );
    let activation = block::Height(3_543_405);
    assert_eq!(
        Version::min_remote_for_height(&Mainnet, activation.previous().unwrap()),
        Version(170_160),
    );
    assert_eq!(
        Version::min_remote_for_height(&Mainnet, activation),
        Version(170_190),
    );
}

/// ZIP 280's NU8 minimum versions apply from the public Testnet activation height.
#[test]
fn nu8_peer_versions_follow_zip_280() {
    let testnet = Network::new_default_testnet();

    assert_eq!(
        Version::min_specified_for_upgrade(&Mainnet, Nu8),
        Version(170_210)
    );
    assert_eq!(
        Version::min_specified_for_upgrade(&testnet, Nu8),
        Version(170_200)
    );

    let activation = Nu8
        .activation_height(&testnet)
        .expect("public Testnet schedules NU8");
    assert_eq!(
        Version::min_remote_for_height(&testnet, activation.previous().unwrap()),
        Version(170_180),
    );
    assert_eq!(
        Version::min_remote_for_height(&testnet, activation),
        Version(170_200),
    );
}

/// NU9 keeps NU8's minimum peer versions until a ZIP assigns its own.
#[test]
fn nu9_peer_versions_match_nu8() {
    // TODO(NU9): check NU9's own versions once a ZIP assigns them.
    for network in test_networks::all_kinds() {
        assert_eq!(
            Version::min_specified_for_upgrade(&network, Nu9),
            Version::min_specified_for_upgrade(&network, Nu8),
            "{network}",
        );
        assert!(
            Version::min_specified_for_upgrade(&network, Nu9) <= CURRENT_NETWORK_PROTOCOL_VERSION,
            "{network}",
        );
    }
}

/// Mainnet peers can negotiate the required version on both sides of NU8.
#[test]
fn mainnet_nu8_peer_version() {
    let _test_guard = zebra_test::init();
    let activation = block::Height(3_685_000);

    assert_eq!(CURRENT_NETWORK_PROTOCOL_VERSION, Version(170_210));
    assert_eq!(
        Version::min_remote_for_height(&Mainnet, activation.previous().unwrap()),
        Version(170_190)
    );
    assert_eq!(
        Version::min_remote_for_height(&Mainnet, activation),
        Version(170_210)
    );
}

/// Test the min_specified_for_upgrade and min_specified_for_height functions for `network` with
/// extreme values.
fn version_extremes(network: &Network) {
    let _init_guard = zebra_test::init();

    assert_eq!(
        Version::min_specified_for_height(network, block::Height(0)),
        Version::min_specified_for_upgrade(network, BeforeOverwinter),
    );

    // We assume that the last version we know about continues forever
    // (even if we suspect that won't be true)
    assert_ne!(
        Version::min_specified_for_height(network, block::Height::MAX),
        Version::min_specified_for_upgrade(network, BeforeOverwinter),
    );
}

#[test]
fn version_consistent_mainnet() {
    version_consistent(&Mainnet)
}

#[test]
fn version_consistent_testnet() {
    version_consistent(&Network::new_default_testnet())
}

/// Check that the min_specified_for_upgrade and min_specified_for_height functions
/// are consistent for `network`.
fn version_consistent(network: &Network) {
    let _init_guard = zebra_test::init();

    let highest_network_upgrade = NetworkUpgrade::current(network, block::Height::MAX);
    assert!(
        matches!(
            highest_network_upgrade,
            Nu6 | Nu6_1 | Nu6_2 | Nu6_3 | Nu7 | Nu8 | Nu9
        ),
        "expected coverage of all network upgrades: \
        add the new network upgrade to the list in this test"
    );

    for &network_upgrade in &[
        BeforeOverwinter,
        Overwinter,
        Sapling,
        Blossom,
        Heartwood,
        Canopy,
        Nu5,
        Nu6,
        Nu6_1,
        Nu6_2,
        Nu6_3,
        Nu7,
        Nu8,
        Nu9,
    ] {
        let height = network_upgrade.activation_height(network);
        if let Some(height) = height {
            assert_eq!(
                Version::min_specified_for_upgrade(network, network_upgrade),
                Version::min_specified_for_height(network, height)
            );
        }
    }
}

#[test]
fn only_unpruned_node_network_serves_full_history() {
    assert!(PeerServices::NODE_NETWORK.serves_full_history());
    assert!(!(PeerServices::NODE_NETWORK | PeerServices::NODE_PRUNED).serves_full_history());
    assert!(!PeerServices::NODE_PRUNED.serves_full_history());
    assert!(!PeerServices::empty().serves_full_history());
}
