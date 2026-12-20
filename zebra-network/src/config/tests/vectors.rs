//! Fixed test vectors for zebra-network configuration.

use zebra_chain::{
    block::Height,
    parameters::{
        constants::magics,
        subsidy::FundingStreamReceiver,
        testnet::{self, ConfiguredFundingStreams},
        Magic, Network, NetworkUpgrade,
    },
};

use crate::{
    constants::{INBOUND_PEER_LIMIT_MULTIPLIER, OUTBOUND_PEER_LIMIT_MULTIPLIER},
    Config,
};

#[test]
fn parse_config_listen_addr() {
    let _init_guard = zebra_test::init();

    let fixtures = vec![
        ("listen_addr = '0.0.0.0'", "0.0.0.0:8233"),
        ("listen_addr = '0.0.0.0:9999'", "0.0.0.0:9999"),
        (
            "listen_addr = '0.0.0.0'\nnetwork = 'Testnet'",
            "0.0.0.0:18233",
        ),
        (
            "listen_addr = '0.0.0.0:8233'\nnetwork = 'Testnet'",
            "0.0.0.0:8233",
        ),
        ("listen_addr = '[::]'", "[::]:8233"),
        ("listen_addr = '[::]:9999'", "[::]:9999"),
        ("listen_addr = '[::]'\nnetwork = 'Testnet'", "[::]:18233"),
        (
            "listen_addr = '[::]:8233'\nnetwork = 'Testnet'",
            "[::]:8233",
        ),
        ("listen_addr = '[::1]:8233'", "[::1]:8233"),
        ("listen_addr = '[2001:db8::1]:8233'", "[2001:db8::1]:8233"),
    ];

    for (config, value) in fixtures {
        let config: Config = toml::from_str(config).unwrap();
        assert_eq!(config.listen_addr.to_string(), value);
    }
}

/// Make sure the peer connection limits are consistent with each other.
#[test]
fn ensure_peer_connection_limits_consistent() {
    let _init_guard = zebra_test::init();

    // Zebra should allow more inbound connections, to avoid connection exhaustion
    const {
        assert!(INBOUND_PEER_LIMIT_MULTIPLIER > OUTBOUND_PEER_LIMIT_MULTIPLIER);
    };

    let config = Config::default();

    assert!(
        config.peerset_inbound_connection_limit() - config.peerset_outbound_connection_limit()
            >= 50,
        "default config should allow more inbound connections, to avoid connection exhaustion",
    );
}

#[test]
fn testnet_params_serialization_roundtrip() {
    let _init_guard = zebra_test::init();

    let config = Config {
        network: testnet::Parameters::build()
            .with_network_magic(Magic([0; 4]))
            .unwrap()
            .with_disable_pow(true)
            .to_network()
            .expect("failed to build configured network"),
        initial_testnet_peers: [].into(),
        ..Config::default()
    };

    let serialized = toml::to_string(&config).unwrap();
    let deserialized: Config = toml::from_str(&serialized).unwrap();

    assert_eq!(config, deserialized);
}

#[test]
fn default_config_uses_ipv6() {
    let _init_guard = zebra_test::init();
    let config = Config::default();

    assert_eq!(config.listen_addr.to_string(), "[::]:8233");
    assert!(config.listen_addr.is_ipv6());
}

#[test]
fn parse_config_initial_peers() {
    let _init_guard = zebra_test::init();

    let fixtures: Vec<(&str, Vec<&str>)> = vec![
        (
            "initial_mainnet_peers = ['203.0.113.1:8233', 'seeder.example.com:8233']",
            vec!["203.0.113.1:8233", "seeder.example.com:8233"],
        ),
        (
            "initial_mainnet_peers = '203.0.113.1:8233,seeder.example.com:8233'",
            vec!["203.0.113.1:8233", "seeder.example.com:8233"],
        ),
        (
            "initial_mainnet_peers = '203.0.113.1:8233'",
            vec!["203.0.113.1:8233"],
        ),
        (
            "initial_mainnet_peers = ' 203.0.113.1:8233 , [2001:db8::1]:8233 ,'",
            vec!["203.0.113.1:8233", "[2001:db8::1]:8233"],
        ),
        (
            "initial_mainnet_peers = '203.0.113.1:8233,203.0.113.1:8233'",
            vec!["203.0.113.1:8233"],
        ),
        ("initial_mainnet_peers = ''", vec![]),
        ("initial_mainnet_peers = ' , '", vec![]),
        ("initial_mainnet_peers = []", vec![]),
        (
            "initial_mainnet_peers = [' 203.0.113.1:8233 ', '']",
            vec!["203.0.113.1:8233"],
        ),
        (
            "initial_mainnet_peers = ['2001:db8::0:8233']",
            vec!["2001:db8::0:8233"],
        ),
    ];

    for (config, expected) in fixtures {
        let config: Config = toml::from_str(config).unwrap();
        assert_eq!(
            config.initial_mainnet_peers.iter().collect::<Vec<_>>(),
            expected,
        );
    }

    let error = toml::from_str::<Config>("initial_mainnet_peers = 8233")
        .expect_err("a number is not a peer list")
        .to_string();
    assert!(error.contains("comma-separated string"), "{error}");
}

#[test]
fn parse_config_rejects_malformed_initial_peers() {
    let _init_guard = zebra_test::init();

    let fixtures = [
        ("Mainnet", "initial_mainnet_peers", "203.0.113.1"),
        ("Mainnet", "initial_mainnet_peers", "seeder.example.com"),
        ("Mainnet", "initial_mainnet_peers", "[2001:db8::1]"),
        ("Mainnet", "initial_mainnet_peers", "::1"),
        ("Mainnet", "initial_mainnet_peers", "2001:db8::1"),
        ("Mainnet", "initial_mainnet_peers", ":8233"),
        ("Mainnet", "initial_mainnet_peers", "203.0.113.1:65536"),
        (
            "Mainnet",
            "initial_mainnet_peers",
            "a.example.com:8233 b.example.com:8233",
        ),
        (
            "Mainnet",
            "initial_mainnet_peers",
            "a.example.com;b.example.com:8233",
        ),
        ("Testnet", "initial_testnet_peers", "203.0.113.1:port"),
    ];

    for (network, field_name, peer) in fixtures {
        let config = format!("network = '{network}'\n{field_name} = '203.0.113.2:8233,{peer}'");
        let error = toml::from_str::<Config>(&config)
            .expect_err("a peer without a valid host and port is rejected")
            .to_string();
        assert!(
            error.contains(&format!("{peer:?} in {field_name}")),
            "{error}"
        );
    }

    // TOML literal strings can't contain a NUL, so this needs a basic string escape.
    let error =
        toml::from_str::<Config>(r#"initial_mainnet_peers = "seeder\u0000.example.com:8233""#)
            .expect_err("a peer with a NUL in its host is rejected")
            .to_string();
    assert!(
        error.contains(r#""seeder\0.example.com:8233" in initial_mainnet_peers"#),
        "{error}"
    );
}

#[test]
fn parse_config_ignores_unused_initial_peers() {
    let _init_guard = zebra_test::init();

    let config: Config = toml::from_str(
        "network = 'Mainnet'\n\
         initial_testnet_peers = ['seeder.example.com']",
    )
    .expect("the testnet peer list is unused on Mainnet");
    assert!(config.initial_testnet_peers.contains("seeder.example.com"));

    toml::from_str::<Config>(
        "network = 'Testnet'\n\
         initial_mainnet_peers = ['seeder.example.com']",
    )
    .expect("the mainnet peer list is unused on Testnet");

    let config: Config = toml::from_str(
        "network = 'Regtest'\n\
         initial_testnet_peers = ['dnsseed.testnet.z.cash', '127.0.0.1:18233']",
    )
    .expect("public seeds are ignored on Regtest");
    assert_eq!(
        config.initial_peer_hostnames().iter().collect::<Vec<_>>(),
        vec!["127.0.0.1:18233"]
    );

    toml::from_str::<Config>(
        "network = 'Regtest'\n\
         initial_testnet_peers = ['127.0.0.1']",
    )
    .expect_err("a local Regtest peer without a port is rejected");
}

#[test]
fn funding_streams_serialization_roundtrip() {
    let _init_guard = zebra_test::init();

    let fs = testnet::Parameters::default()
        .funding_streams()
        .iter()
        .map(ConfiguredFundingStreams::from)
        .collect();

    let config = Config {
        network: testnet::Parameters::build()
            .with_network_magic(Magic([0; 4]))
            .unwrap()
            .with_funding_streams(fs)
            .to_network()
            .expect("failed to build configured network"),
        initial_testnet_peers: [].into(),
        ..Config::default()
    };

    let serialized = toml::to_string(&config).unwrap();
    let deserialized: Config = toml::from_str(&serialized).unwrap();

    assert_eq!(config, deserialized);
}

#[test]
fn empty_funding_streams_survive_configuration_roundtrip() {
    let _init_guard = zebra_test::init();
    let config = Config {
        network: testnet::Parameters::build()
            .with_network_magic(Magic([0; 4]))
            .unwrap()
            .with_funding_streams(Vec::new())
            .to_network()
            .unwrap(),
        initial_testnet_peers: [].into(),
        ..Config::default()
    };
    let deserialized: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
    let Network::Testnet(params) = deserialized.network else {
        panic!("configured Testnet must stay a Testnet");
    };
    assert!(params.funding_streams().is_empty());

    let omitted: Config =
        toml::from_str("network = 'Testnet'\n[testnet_parameters]\ncheckpoints = true\n").unwrap();
    let Network::Testnet(params) = omitted.network else {
        panic!("configured Testnet must stay a Testnet");
    };
    assert_eq!(
        params.funding_streams(),
        testnet::Parameters::default().funding_streams(),
    );
}

#[test]
fn funding_stream_extension_rejects_zero_address_period() {
    let _init_guard = zebra_test::init();
    let config = r#"
network = "Testnet"
initial_testnet_peers = []
[testnet_parameters]
network_magic = [0, 0, 0, 0]
checkpoints = true
pre_blossom_halving_interval = 1
extend_funding_stream_addresses_as_required = true
"#;
    assert!(toml::from_str::<Config>(config).is_err());
}

/// Checks that a configured Testnet's temporary Orchard-disabling soft fork height
/// survives a serialization round-trip.
#[test]
fn temporary_orchard_disabling_soft_fork_height_serialization_roundtrip() {
    let _init_guard = zebra_test::init();

    let soft_fork_height = Height(2_000_000);

    let config = Config {
        network: testnet::Parameters::build()
            .with_network_magic(Magic([0; 4]))
            .unwrap()
            .with_temporary_orchard_disabling_soft_fork_height(soft_fork_height)
            .to_network()
            .expect("failed to build configured network"),
        initial_testnet_peers: [].into(),
        ..Config::default()
    };

    let serialized = toml::to_string(&config).unwrap();
    let deserialized: Config = toml::from_str(&serialized).unwrap();

    assert_eq!(config, deserialized);

    // The configured height must be preserved through the round-trip.
    let Network::Testnet(params) = &deserialized.network else {
        panic!("deserialized network must be a Testnet");
    };
    assert_eq!(
        params.temporary_orchard_disabling_soft_fork_height(),
        Some(soft_fork_height),
    );
}

/// Coalesced upgrades must not acquire earlier Regtest defaults after serialization.
#[test]
fn coincident_regtest_upgrades_preserve_activation_on_roundtrip() {
    let _init_guard = zebra_test::init();
    let config: Config = toml::from_str(
        "network = 'Regtest'\n\
         [testnet_parameters.activation_heights]\n\
         Overwinter = 10\n\
         NU7 = 10\n",
    )
    .unwrap();
    let restored: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();

    for network in [&config.network, &restored.network] {
        assert_eq!(
            NetworkUpgrade::current(network, Height(9)),
            NetworkUpgrade::Genesis
        );
        assert_eq!(
            NetworkUpgrade::current(network, Height(10)),
            NetworkUpgrade::Nu7
        );
    }
    assert_eq!(config, restored);
}

/// Checks that a Regtest configured to forbid unshielded coinbase spends survives a
/// serialization round-trip, and that the flag does not change the network's identity.
#[test]
fn regtest_should_allow_unshielded_coinbase_spends_serialization_roundtrip() {
    let _init_guard = zebra_test::init();

    let config = Config {
        network: Network::new_regtest(testnet::RegtestParameters {
            should_allow_unshielded_coinbase_spends: Some(false),
            ..Default::default()
        }),
        initial_testnet_peers: [].into(),
        ..Config::default()
    };

    // Forbidding unshielded coinbase spends must not stop the network from being Regtest.
    assert!(config.network.is_regtest());

    let serialized = toml::to_string(&config).unwrap();
    let deserialized: Config = toml::from_str(&serialized).unwrap();

    assert_eq!(config, deserialized);
    assert!(deserialized.network.is_regtest());

    let Network::Testnet(params) = &deserialized.network else {
        panic!("deserialized network must be Regtest");
    };
    assert!(!params.should_allow_unshielded_coinbase_spends());
}

/// Checks that the Regtest-only `should_allow_unshielded_coinbase_spends` knob is rejected
/// on a configured Testnet rather than silently ignored.
#[test]
fn should_allow_unshielded_coinbase_spends_rejected_on_testnet() {
    let _init_guard = zebra_test::init();

    let toml = "network = 'Testnet'\n\n[testnet_parameters]\nshould_allow_unshielded_coinbase_spends = true\n";
    let err = toml::from_str::<Config>(toml)
        .expect_err("configured Testnet must reject the Regtest-only field");

    assert!(
        err.to_string()
            .contains("should_allow_unshielded_coinbase_spends"),
        "unexpected error: {err}"
    );
}

/// A configured reissuance height must survive serialization and reject invalid boundaries.
#[test]
fn nsm_reissuance_configuration_is_validated() {
    let _init_guard = zebra_test::init();
    let configuration = |height| {
        format!(
            "network = 'Regtest'\n\
             [testnet_parameters]\n\
             nsm_reissuance_height = {height}\n\
             [testnet_parameters.activation_heights]\n\
             NU7 = 9\n"
        )
    };
    let config: Config = toml::from_str(&configuration(12)).unwrap();
    let config: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
    let reserve = zebra_chain::amount::Amount::try_from(100_000_000).unwrap();
    assert_eq!(
        zebra_chain::parameters::subsidy::additional_block_subsidy(
            Height(11),
            &config.network,
            reserve
        )
        .zatoshis(),
        0,
    );
    assert!(
        zebra_chain::parameters::subsidy::additional_block_subsidy(
            Height(12),
            &config.network,
            reserve
        )
        .zatoshis()
            > 0
    );

    assert!(toml::from_str::<Config>(
        &configuration(12).replace("nsm_reissuance_height", "zip234_deployment_height")
    )
    .is_err());
    for height in [0, 8, u32::MAX] {
        assert!(toml::from_str::<Config>(&configuration(height)).is_err());
    }
    assert!(toml::from_str::<Config>(
        "network = 'Regtest'\n[testnet_parameters]\nnsm_reissuance_height = 12\n"
    )
    .is_err());
    let config: Config = toml::from_str(
        "network = 'Regtest'\n[testnet_parameters]\ninitial_nsm_value_balance = 100000000\n\
         [testnet_parameters.activation_heights]\nNU7 = 9\n",
    )
    .unwrap();
    assert_eq!(config.network.initial_nsm_value_balance(), reserve);
    let roundtrip: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
    assert_eq!(roundtrip.network, config.network);
    assert_eq!(
        zebra_chain::parameters::subsidy::additional_block_subsidy(
            Height(9),
            &roundtrip.network,
            reserve
        )
        .zatoshis(),
        0,
    );
}

#[test]
fn public_nsm_seed_survives_config_roundtrip_and_rejects_override() {
    for (configuration, is_public_testnet) in [
        ("network = 'Testnet'", true),
        (
            "network = 'Testnet'\n[testnet_parameters]\ncheckpoints = true\ninitial_nsm_value_balance = 55768414957\n",
            true,
        ),
        (
            "network = 'Testnet'\n[testnet_parameters]\nnetwork_name = 'MyTestnet'\ncheckpoints = true\n",
            false,
        ),
    ] {
        let public: Config = toml::from_str(configuration).unwrap();
        let roundtrip: Config = toml::from_str(&toml::to_string(&public).unwrap()).unwrap();
        assert_eq!(public.network, roundtrip.network);
        assert_eq!(roundtrip.network.is_default_testnet(), is_public_testnet);
        assert_eq!(
            roundtrip.network.initial_nsm_value_balance().zatoshis(),
            55_768_414_957
        );
    }
    let configuration = |seed| {
        format!("network = 'Testnet'\n[testnet_parameters]\ninitial_nsm_value_balance = {seed}\n")
    };
    assert!(toml::from_str::<Config>(&configuration(0)).is_err());

    let private: Config = toml::from_str(
        "network = 'Testnet'\ninitial_testnet_peers = []\n[testnet_parameters]\ncheckpoints = true\nnetwork_magic = [0, 0, 0, 0]\ninitial_nsm_value_balance = 55768414957\n",
    )
    .unwrap();
    assert_eq!(
        private.network.initial_nsm_value_balance().zatoshis(),
        55_768_414_957,
    );
}

#[test]
fn incompatible_testnet_requires_isolated_magic() {
    let _init_guard = zebra_test::init();
    let uppercase_seed = Config::default()
        .initial_testnet_peers
        .first()
        .unwrap()
        .to_ascii_uppercase();

    // None of these peer lists can guarantee isolation from public Testnet.
    for peers in [format!("{uppercase_seed:?}"), String::new()] {
        let config = format!(
            "network = 'Testnet'\n\
             initial_testnet_peers = [{peers}]\n\
             [testnet_parameters]\n\
             checkpoints = true\n\
             temporary_orchard_disabling_soft_fork_height = 2000000\n"
        );
        assert!(toml::from_str::<Config>(&config).is_err());
        assert!(toml::from_str::<Config>(&format!(
            "{config}network_magic = {:?}\n",
            magics::TESTNET.0,
        ))
        .is_err());
    }

    let private: Config = toml::from_str(
        "network = 'Testnet'\n\
         initial_testnet_peers = ['127.0.0.1:18233']\n\
         [testnet_parameters]\n\
         checkpoints = true\n\
         network_magic = [0, 0, 0, 0]\n\
         temporary_orchard_disabling_soft_fork_height = 2000000\n",
    )
    .unwrap();
    assert_eq!(private.network.magic(), Magic([0; 4]));
    assert_eq!(private.network.initial_nsm_value_balance().zatoshis(), 0);
    let Network::Testnet(params) = private.network else {
        panic!("configured Testnet must stay a Testnet");
    };
    assert_eq!(
        params.temporary_orchard_disabling_soft_fork_height(),
        Some(Height(2_000_000)),
    );

    let public: Config = toml::from_str(&format!(
        "network = 'Testnet'\n\
         initial_testnet_peers = [{uppercase_seed:?}]\n\
         [testnet_parameters]\n\
         checkpoints = true\n\
         network_magic = {:?}\n",
        magics::TESTNET.0,
    ))
    .unwrap();
    assert_eq!(public.network, Network::new_default_testnet());
}

#[test]
fn legacy_public_testnet_overrides_require_migration() {
    let public: Config = toml::from_str(
        "network = 'Testnet'\ninitial_testnet_peers = []\n\
         [testnet_parameters]\ncheckpoints = true\n",
    )
    .unwrap();
    assert!(public.network.is_default_testnet());

    let mut pre_nu8: testnet::ConfiguredActivationHeights = public.network.activation_list().into();
    pre_nu8.nu8 = None;
    let with_activation_heights = |activation_heights| Config {
        network: testnet::Parameters::build()
            .with_activation_heights(activation_heights)
            .unwrap()
            .to_network()
            .unwrap(),
        ..public.clone()
    };
    let without_nu7 = with_activation_heights(testnet::ConfiguredActivationHeights {
        nu7: None,
        ..pre_nu8
    });
    let without_nu8 = with_activation_heights(pre_nu8);

    let mut legacy_funding = public.clone();
    let mut streams: Vec<ConfiguredFundingStreams> = public
        .network
        .all_funding_streams()
        .iter()
        .map(Into::into)
        .collect();
    streams
        .last_mut()
        .unwrap()
        .height_range
        .as_mut()
        .unwrap()
        .end = Height(4_476_000);
    legacy_funding.network = testnet::Parameters::build()
        .with_funding_streams(streams)
        .to_network()
        .unwrap();

    for legacy in [without_nu7, without_nu8, legacy_funding] {
        let mut serialized: toml::Value =
            toml::from_str(&toml::to_string(&legacy).unwrap()).unwrap();
        assert!(serialized.clone().try_into::<Config>().is_err());
        serialized["network"].as_table_mut().unwrap().insert(
            "network_magic".to_string(),
            toml::Value::Array([0, 0, 0, 0].into_iter().map(toml::Value::Integer).collect()),
        );
        let isolated: Config = serialized.try_into().unwrap();
        assert_eq!(isolated.network.magic(), Magic([0; 4]));
        assert!(!isolated.network.is_default_testnet());
    }
}

#[test]
fn empty_funding_ranges_allow_address_auto_extension() {
    for network in ["Testnet", "Regtest"] {
        let config: Config = toml::from_str(&format!(
            "network = '{network}'\n\
             initial_testnet_peers = []\n\
             [testnet_parameters]\n\
             checkpoints = {}\n\
             network_magic = [0, 0, 0, 0]\n\
             extend_funding_stream_addresses_as_required = true\n\
             funding_streams = [\
               {{ height_range = {{ start = 0, end = 0 }}, recipients = [{{ receiver = 'ECC', numerator = 7, addresses = [] }}] }},\
               {{ height_range = {{ start = 1, end = 2 }}, recipients = [{{ receiver = 'Deferred', numerator = 12 }}] }}\
             ]\n",
            network == "Testnet",
        ))
        .unwrap();
        assert!(config.network.funding_streams(Height(0)).is_none());
        assert_eq!(
            config
                .network
                .funding_streams(Height(1))
                .unwrap()
                .recipients()[&FundingStreamReceiver::Deferred]
                .numerator(),
            12,
        );
        assert!(
            config.network.all_funding_streams()[0].recipients()[&FundingStreamReceiver::Ecc]
                .addresses()
                .is_empty()
        );
    }
}

#[test]
fn empty_funding_streams_reject_legacy_declarations() {
    let _init_guard = zebra_test::init();

    for network in ["Testnet", "Regtest"] {
        let checkpoints = network == "Testnet";
        for legacy_field in ["pre_nu6_funding_streams", "post_nu6_funding_streams"] {
            let config = format!(
                "network = '{network}'\n\
                 initial_testnet_peers = []\n\
                 [testnet_parameters]\n\
                 checkpoints = {checkpoints}\n\
                 network_magic = [0, 0, 0, 0]\n\
                 funding_streams = []\n\
                 {legacy_field} = {{ height_range = {{ start = 1, end = 2 }}, recipients = [{{ receiver = 'Deferred', numerator = 1 }}] }}\n"
            );
            assert!(toml::from_str::<Config>(&config).is_err());

            // Omitting the new field must retain the requested legacy payout.
            let config: Config =
                toml::from_str(&config.replace("funding_streams = []\n", "")).unwrap();
            assert_eq!(
                config
                    .network
                    .funding_streams(Height(1))
                    .unwrap()
                    .recipients()[&FundingStreamReceiver::Deferred]
                    .numerator(),
                1,
            );
        }
    }
}

#[test]
fn legacy_funding_streams_combine_with_disjoint_nonempty_lists() {
    let _init_guard = zebra_test::init();

    for network in ["Testnet", "Regtest"] {
        let checkpoints = network == "Testnet";
        let config: Config = toml::from_str(&format!(
            "network = '{network}'\n\
             initial_testnet_peers = []\n\
             [testnet_parameters]\n\
             checkpoints = {checkpoints}\n\
             network_magic = [0, 0, 0, 0]\n\
             pre_nu6_funding_streams = {{ height_range = {{ start = 1, end = 4 }}, recipients = [{{ receiver = 'Deferred', numerator = 1 }}] }}\n\
             post_nu6_funding_streams = {{ height_range = {{ start = 4, end = 5 }}, recipients = [{{ receiver = 'Deferred', numerator = 2 }}] }}\n\
             funding_streams = [{{ height_range = {{ start = 5, end = 6 }}, recipients = [{{ receiver = 'Deferred', numerator = 3 }}] }}]\n"
        ))
        .unwrap();

        for (height, numerator) in [(3, 1), (4, 2), (5, 3)] {
            assert_eq!(
                config
                    .network
                    .funding_streams(Height(height))
                    .unwrap()
                    .recipients()[&FundingStreamReceiver::Deferred]
                    .numerator(),
                numerator,
            );
        }
    }
}

#[test]
fn legacy_post_nu6_defaults_do_not_depend_on_pre_nu6_streams() {
    let defaults = testnet::Parameters::default();
    let expected = &defaults.funding_streams()[1];

    for pre_nu6 in ["", "pre_nu6_funding_streams = {}\n"] {
        let config: Config = toml::from_str(&format!(
            "network = 'Testnet'\n\
             initial_testnet_peers = []\n\
             [testnet_parameters]\n\
             network_magic = [0, 0, 0, 0]\n\
             checkpoints = true\n\
             {pre_nu6}\
             post_nu6_funding_streams = {{}}\n"
        ))
        .unwrap();
        assert_eq!(
            config
                .network
                .funding_streams(expected.height_range().start),
            Some(expected),
        );
    }
}

#[test]
fn incompatible_testnet_rejects_public_seed_aliases() {
    for seed in [
        "DNSSEED.TESTNET.Z.CASH:18233",
        "dnsseed.testnet.z.cash.:18233",
        "DNSSEED.Z.CASH.:8233",
        "MAINNET.ZODL.COM:8233",
        "dnsseed.testnet.zodl.com.:18233",
    ] {
        let config = format!(
            "network = 'Testnet'\n\
             initial_testnet_peers = ['{seed}']\n\
             [testnet_parameters]\n\
             network_magic = [0, 0, 0, 0]\n\
             checkpoints = true\n\
             disable_pow = true\n"
        );
        assert!(toml::from_str::<Config>(&config).is_err(), "{seed}");
    }
}

#[test]
fn configured_testnets_have_isolated_peer_caches() {
    let cache = crate::config::CacheDir::custom_path("cache");
    let networks = [0, 1].map(|byte| {
        testnet::Parameters::build()
            .with_network_magic(Magic([byte; 4]))
            .unwrap()
            .to_network()
            .unwrap()
    });
    assert_ne!(
        cache.peer_cache_file_path(&networks[0]),
        cache.peer_cache_file_path(&networks[1]),
    );
    for network in networks {
        assert_ne!(
            cache.peer_cache_file_path(&network),
            cache.peer_cache_file_path(&Network::new_default_testnet()),
        );
    }
}

#[tokio::test]
async fn regtest_skips_public_seed_resolution() {
    let mut config = Config {
        network: Network::new_regtest(Default::default()),
        ..Config::default()
    };
    assert!(config.initial_peer_hostnames().is_empty());
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), config.initial_peers())
            .await
            .unwrap()
            .is_empty()
    );

    config
        .initial_testnet_peers
        .insert("127.0.0.1:18233".into());
    let peers = tokio::time::timeout(std::time::Duration::from_secs(1), config.initial_peers())
        .await
        .unwrap();
    assert_eq!(peers, ["127.0.0.1:18233".parse().unwrap()].into());
}

#[tokio::test]
async fn peer_cache_keeps_new_responders_and_bounds_the_startup_fallback() {
    use crate::{constants::MAX_PEER_DISK_CACHE_SIZE, PeerSocketAddr};
    use std::collections::HashSet;

    let cache = tempfile::tempdir().unwrap();
    let config = Config {
        cache_dir: crate::config::CacheDir::custom_path(cache.path()),
        ..Config::default()
    };
    let file = config
        .cache_dir
        .peer_cache_file_path(&config.network)
        .unwrap();
    let addr = |i| PeerSocketAddr::from(([127, 0, 0, i], 8233));
    let old: HashSet<_> = (1..=u8::try_from(MAX_PEER_DISK_CACHE_SIZE).unwrap())
        .map(addr)
        .collect();
    let recent: HashSet<_> = [addr(1), addr(201), addr(202)].into();

    config.update_peer_cache(old.clone()).await.unwrap();
    for _ in 0..4 {
        config
            .write_peer_cache(recent.clone(), Some(Default::default()))
            .await
            .unwrap();
        let loaded = config.load_peer_cache().await.unwrap();
        assert_eq!(loaded.len(), MAX_PEER_DISK_CACHE_SIZE);
        assert!(recent.is_subset(&loaded));
        assert!(loaded.difference(&recent).all(|peer| old.contains(peer)));
    }

    let before = std::fs::read(&file).unwrap();
    config.update_peer_cache(HashSet::new()).await.unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), before);
    config
        .write_peer_cache(old.clone(), Some(Default::default()))
        .await
        .unwrap();
    assert_eq!(config.load_peer_cache().await.unwrap(), old);

    config.update_peer_cache(recent.clone()).await.unwrap();
    assert_eq!(config.load_peer_cache().await.unwrap(), recent);
}

#[tokio::test]
async fn peer_cache_reads_only_complete_addresses_from_the_main_file() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        cache_dir: crate::CacheDir::custom_path(dir.path()),
        ..Config::default()
    };
    let file = config
        .cache_dir
        .peer_cache_file_path(&config.network)
        .unwrap();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file.with_extension("peers.pending"), "127.0.0.9:8233").unwrap();
    let mut data =
        b"127.0.0.1:8233\n\xff\n# fallback\n[::ffff:127.0.0.1]:8233\n127.0.0.2:8233\n".to_vec();
    let partial = b"\n127.0.0.3:823";
    data.resize(8 * 1024 - partial.len(), b'x');
    data.extend_from_slice(partial);
    data.extend_from_slice(b"3\n");
    std::fs::write(file, data).unwrap();

    let peers = config.load_cached_peers().await.unwrap();
    assert_eq!(peers.primary, ["127.0.0.1:8233".parse().unwrap()].into());
    assert_eq!(peers.fallback, ["127.0.0.2:8233".parse().unwrap()].into());
}

#[tokio::test]
async fn peer_cache_promotes_only_responders_and_keeps_seeds_out_of_the_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let seed = "127.0.0.1:9000";
    let config = Config {
        cache_dir: crate::CacheDir::custom_path(dir.path()),
        initial_mainnet_peers: [seed.to_owned()].into(),
        ..Config::default()
    };
    let seed = seed.parse().unwrap();
    let a = "127.0.0.2:8233".parse().unwrap();
    let b = "127.0.0.3:8233".parse().unwrap();
    let c = "127.0.0.4:8233".parse().unwrap();
    config.update_peer_cache([a, seed, b].into()).await.unwrap();
    config
        .write_peer_cache([c, b].into(), Some(Default::default()))
        .await
        .unwrap();

    let peers = config.initial_peers_with_sources().await;
    assert_eq!(peers.configured, [seed].into());
    assert!(peers.cached.contains(&seed));
    assert_eq!(peers.fallback, [a].into());
    assert_eq!(peers.all, [a, b, c, seed].into());

    let file = config
        .cache_dir
        .peer_cache_file_path(&config.network)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "127.0.0.3:8233\n127.0.0.4:8233\n# fallback\n127.0.0.1:9000\n127.0.0.2:8233"
    );
    assert!(!file.with_extension("peers.pending").exists());
    std::fs::remove_file(file).unwrap();
    config
        .write_peer_cache([a].into(), Some(Default::default()))
        .await
        .unwrap();
    assert_eq!(config.load_peer_cache().await.unwrap(), [a].into());
}

#[test]
fn peer_cache_reads_a_complete_snapshot_during_replacement() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let cache = tempfile::tempdir().unwrap();
        let config = Config {
            cache_dir: crate::config::CacheDir::custom_path(cache.path()),
            ..Config::default()
        };
        let addr = |i| crate::PeerSocketAddr::from(([127, 0, 0, i], 8233));
        config
            .update_peer_cache([addr(1), addr(2)].into())
            .await
            .unwrap();
        config
            .write_peer_cache([addr(3)].into(), Some(Default::default()))
            .await
            .unwrap();

        // Queue the read on the only blocking worker, then finish it without polling
        // its async caller again until the replacement has been written.
        let (release, wait) = tokio::sync::oneshot::channel();
        let worker = tokio::task::spawn_blocking(move || wait.blocking_recv().unwrap());
        let read = config.load_peer_cache();
        futures::pin_mut!(read);
        assert!(futures::poll!(read.as_mut()).is_pending());
        release.send(()).unwrap();
        worker.await.unwrap();
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        config
            .update_peer_cache([addr(3), addr(4)].into())
            .await
            .unwrap();
        assert_eq!(read.await.unwrap(), [addr(1), addr(2), addr(3)].into());
        assert_eq!(
            config.load_peer_cache().await.unwrap(),
            [addr(3), addr(4)].into()
        );
    });
}

/// Test that failing DNS doesn't stop Zebra loading its cached peers.
#[tokio::test(start_paused = true)]
async fn failing_dns_returns_cached_peers() {
    let _init_guard = zebra_test::init();

    let peer_cache_dir =
        tempfile::tempdir().expect("creating a temporary cache directory should succeed");
    let config = Config {
        cache_dir: crate::config::CacheDir::custom_path(peer_cache_dir.path()),
        // The `.invalid` top-level domain never resolves.
        initial_mainnet_peers: ["dns-failure.invalid:8233".to_string()].into(),
        ..Config::default()
    };
    let cached_peers: std::collections::HashSet<crate::PeerSocketAddr> =
        ["127.1.1.1:8233", "127.1.1.2:8233"]
            .into_iter()
            .map(|addr| addr.parse().expect("test peer addresses are valid"))
            .collect();
    config
        .update_peer_cache(cached_peers.clone())
        .await
        .expect("writing the temporary peer cache should succeed");

    let peers = tokio::time::timeout(
        crate::constants::DNS_LOOKUP_TIMEOUT * 3,
        config.initial_peers(),
    )
    .await
    .expect("initial peers are returned without retrying DNS when there are cached peers");

    assert_eq!(peers, cached_peers);
}

#[test]
fn configured_peers_keep_priority_regardless_of_dns_response_order() {
    use super::super::InitialPeers;

    let shared = crate::PeerSocketAddr::from(([127, 0, 0, 1], 8233));
    let public_only = crate::PeerSocketAddr::from(([127, 0, 0, 2], 8233));
    let custom_port = crate::PeerSocketAddr::from(([127, 0, 0, 3], 9000));
    let public = ("mainnet.zodl.com:8233", [shared, public_only].into());
    let configured = ("seed.example:8233", [shared].into());

    for seeds in [[public.clone(), configured.clone()], [configured, public]] {
        let mut peers = InitialPeers::default();
        for (seed, addresses) in seeds {
            peers.add_seed(seed, addresses);
        }
        peers.add_seed("mainnet.zodl.com:9000", [custom_port].into());

        assert_eq!(peers.all, [shared, public_only, custom_port].into());
        assert_eq!(peers.configured, [shared, custom_port].into());
    }
}

#[test]
fn retired_seeds_in_older_configs_keep_public_priority() {
    use super::super::InitialPeers;

    let retired_mainnet = crate::PeerSocketAddr::from(([127, 0, 0, 1], 8233));
    let retired_testnet = crate::PeerSocketAddr::from(([127, 0, 0, 2], 18233));
    let custom_port = crate::PeerSocketAddr::from(([127, 0, 0, 3], 9000));

    let mut peers = InitialPeers::default();
    peers.add_seed("dnsseed.z.cash:8233", [retired_mainnet].into());
    peers.add_seed("dnsseed.testnet.z.cash:18233", [retired_testnet].into());
    peers.add_seed("dnsseed.z.cash:9000", [custom_port].into());

    assert_eq!(
        peers.all,
        [retired_mainnet, retired_testnet, custom_port].into()
    );
    assert_eq!(peers.configured, [custom_port].into());
    for retired in ["dnsseed.z.cash:8233", "dnsseed.testnet.z.cash:18233"] {
        assert_eq!(super::super::seed_metric_label(retired), "custom");
    }
}

#[test]
fn initial_peer_metric_labels_only_name_default_seeders() {
    use super::super::seed_metric_label;

    assert_eq!(
        seed_metric_label("mainnet.zodl.com:8233"),
        "mainnet.zodl.com:8233"
    );
    assert_eq!(
        seed_metric_label("testnet.seeder.zfnd.org:18233"),
        "testnet.seeder.zfnd.org:18233"
    );
    assert_eq!(seed_metric_label("seed.example.internal:18233"), "custom");
    assert_eq!(seed_metric_label("100.64.0.1:18233"), "custom");

    // Near misses of a default seeder are custom entries too.
    for near_miss in [
        "MAINNET.ZODL.COM:8233",
        "mainnet.zodl.com.:8233",
        "mainnet.zodl.com:18233",
        "mainnet.zodl.com:8233x",
    ] {
        assert_eq!(seed_metric_label(near_miss), "custom", "{near_miss}");
    }
}

/// Compact block relay is negotiated with the option name and service bit that Zebra
/// 7.2.0-beta.1 and the draft Compact Block Relay ZIP use, and it is off by default.
///
/// Zebra rejects unknown configuration fields, and peers ignore service bits they don't know, so
/// another name or bit would stop this node negotiating compact relay with those nodes.
#[test]
fn compact_block_relay_uses_the_zip_service_bit_and_option_name() {
    let _init_guard = zebra_test::init();

    assert_eq!(
        crate::protocol::external::types::PeerServices::NODE_COMPACT_BLOCKS.bits(),
        1 << 16,
    );

    assert!(!Config::default().compact_block_relay);

    let config: Config =
        toml::from_str("compact_block_relay = true").expect("the option has this name");
    assert!(config.compact_block_relay);

    toml::from_str::<Config>("experimental_early_block_relay = true")
        .expect_err("the experimental option name is not accepted");
}
