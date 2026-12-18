//! zebra-network initialization tests using fixed configs.
//!
//! ## Failures due to Port Conflicts
//!
//! If the test has a port conflict with another test, or another process, then it will fail.
//! If these conflicts cause test failures, run the tests in an isolated environment.
//!
//! ## Failures due to Configured Network Interfaces
//!
//! If your test environment does not have any IPv6 interfaces configured, skip IPv6 tests
//! by setting the `SKIP_IPV6_TESTS` environmental variable.
//!
//! The other tests need IPv4 localhost on `127.0.0.1`.

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use futures::{channel::mpsc, FutureExt, StreamExt};
use indexmap::IndexSet;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpSocket, TcpStream},
    task::JoinHandle,
};
use tower::{service_fn, Layer, Service, ServiceExt};

use zebra_chain::{
    chain_tip::NoChainTip,
    parameters::{test_networks, Network},
    serialization::DateTime32,
};

use crate::{
    address_book_updater::{change_channel, AddressBookUpdater},
    config::CacheDir,
    connect_isolated_tcp_direct_with_inbound, constants, init,
    meta_addr::MetaAddr,
    peer::{self, ClientTestHarness, ConnectedAddr, HandshakeRequest, OutboundConnectorRequest},
    peer_set::{
        crawler_services,
        initialize::{
            accept_inbound_connections, add_initial_peers, batch_misbehavior_updates,
            crawl_and_dial, open_listener, select_initial_peers, DiscoveredPeer,
            InitialConnections,
        },
        set::MorePeers,
        ActiveConnectionCounter, ConnectionTracker,
    },
    protocol::types::PeerServices,
    AddressBook, BoxError, Config, MisbehaviorReport, PeerAddrState, PeerSocketAddr, Request,
    Response,
};

use Network::*;

/// The amount of time to run the crawler, before testing what it has done.
///
/// Using a very short time can make the crawler not run at all.
const CRAWLER_TEST_DURATION: Duration = Duration::from_secs(10);

/// The crawl timer interval for crawler tests.
///
/// Much shorter than [`CRAWLER_TEST_DURATION`], so the timer refills freed outbound slots many
/// times during each test, rather than only on its first tick.
const CRAWLER_TEST_CRAWL_NEW_PEER_INTERVAL: Duration = Duration::from_millis(100);

/// The deadline for every test connection to be handshaken or rejected by the listener.
const LISTENER_TEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The amount of time to run zcashd-compat listener tests.
const ZCASHD_COMPAT_LISTENER_TEST_DURATION: Duration = Duration::from_millis(500);

/// The amount of time to make the inbound connection acceptor wait between peer connections.
const MIN_INBOUND_PEER_CONNECTION_INTERVAL_FOR_TESTS: Duration = Duration::from_millis(25);

/// The amount of time to wait for the peer set to become ready, or stay unready.
const PEER_SET_BAN_TEST_TIMEOUT: Duration = Duration::from_secs(5);

/// The amount of time a single poll waits for the peer set to route a request, when the test
/// expects the peer set to have no peer left.
///
/// [`PeerSet::poll_ready()`](crate::peer_set::PeerSet) documents that "if there are no ready
/// peers, and no new peers, network requests will pause", so a request that can't be routed
/// hangs rather than failing. A banned peer is dropped on the same poll that sees the ban, so
/// once the ban is visible in the address book this only has to outlast one poll.
const PEER_SET_UNREADY_POLL_TIMEOUT: Duration = Duration::from_millis(500);

/// The number of consecutive unanswered polls that mean the peer set has no peer left.
///
/// Kept below [`constants::PEERSET_BUFFER_SIZE`]: an abandoned request holds its `Buffer` permit
/// until the worker handles it, and the worker can't make progress while there is no peer. The
/// test asserts on the number of abandoned requests, so exceeding the buffer fails rather than
/// hanging.
const PEER_SET_UNREADY_POLLS: usize = 2;

/// The amount of time to wait for a misbehaviour update to be flushed and turned into a ban.
///
/// Misbehaviour updates are batched behind [`constants::MISBEHAVIOR_FLUSH_INTERVAL`] in
/// `initialize()`, so this is derived from that interval rather than hard-coded.
const MISBEHAVIOR_FLUSH_TIMEOUT: Duration =
    constants::MISBEHAVIOR_FLUSH_INTERVAL.saturating_add(Duration::from_secs(5));

/// Test that zebra-network discovers dynamic bind-to-all-interfaces listener ports,
/// and sends them to the `AddressBook`.
///
/// Note: This test doesn't cover local interface or public IP address discovery.
#[tokio::test]
async fn local_listener_unspecified_port_unspecified_addr_v4() {
    let _init_guard = zebra_test::init();

    // these tests might fail on machines with no configured IPv4 addresses
    // (localhost should be enough)
    for network in test_networks::public() {
        local_listener_port_with("0.0.0.0:0".parse().unwrap(), network).await;
    }
}

/// Test that zebra-network discovers dynamic bind-to-all-interfaces listener ports,
/// and sends them to the `AddressBook`.
///
/// Note: This test doesn't cover local interface or public IP address discovery.
#[tokio::test]
async fn local_listener_unspecified_port_unspecified_addr_v6() {
    let _init_guard = zebra_test::init();

    if zebra_test::net::zebra_skip_ipv6_tests() {
        return;
    }

    // these tests might fail on machines with no configured IPv6 addresses
    for network in test_networks::public() {
        local_listener_port_with("[::]:0".parse().unwrap(), network).await;
    }
}

/// Test that zebra-network discovers dynamic localhost listener ports,
/// and sends them to the `AddressBook`.
#[tokio::test]
async fn local_listener_unspecified_port_localhost_addr_v4() {
    let _init_guard = zebra_test::init();

    // these tests might fail on machines with unusual IPv4 localhost configs
    for network in test_networks::public() {
        local_listener_port_with("127.0.0.1:0".parse().unwrap(), network).await;
    }
}

/// Test that zebra-network discovers dynamic localhost listener ports,
/// and sends them to the `AddressBook`.
#[tokio::test]
async fn local_listener_unspecified_port_localhost_addr_v6() {
    let _init_guard = zebra_test::init();

    if zebra_test::net::zebra_skip_ipv6_tests() {
        return;
    }

    // these tests might fail on machines with no configured IPv6 addresses
    for network in test_networks::public() {
        local_listener_port_with("[::1]:0".parse().unwrap(), network).await;
    }
}

/// Test that zebra-network propagates a bound localhost listener port to the `AddressBook`.
#[tokio::test]
async fn local_listener_bound_port_localhost_addr_v4() {
    let _init_guard = zebra_test::init();

    for network in test_networks::public() {
        local_listener_bound_port_with("127.0.0.1:0".parse().unwrap(), network).await;
    }
}

/// Test that zebra-network propagates a bound localhost listener port to the `AddressBook`.
#[tokio::test]
async fn local_listener_bound_port_localhost_addr_v6() {
    let _init_guard = zebra_test::init();

    if zebra_test::net::zebra_skip_ipv6_tests() {
        return;
    }

    for network in test_networks::public() {
        local_listener_bound_port_with("[::1]:0".parse().unwrap(), network).await;
    }
}

/// Test zebra-network with a peer limit of zero peers on mainnet.
/// (Zebra does not support this mode of operation.)
#[tokio::test]
#[should_panic]
async fn peer_limit_zero_mainnet() {
    let _init_guard = zebra_test::init();

    // This test should not require network access, because the connection limit is zero.

    let unreachable_inbound_service =
        service_fn(|_| async { unreachable!("inbound service should never be called") });

    let (_network, address_book) =
        init_with_peer_limit(0, unreachable_inbound_service, Mainnet, None, None).await;
    assert_eq!(
        address_book.lock().unwrap().peers().count(),
        0,
        "expected no peers in Mainnet address book, but got: {:?}",
        address_book.lock().unwrap().address_metrics(Utc::now())
    );
}

/// Test zebra-network with a peer limit of zero peers on testnet.
/// (Zebra does not support this mode of operation.)
#[tokio::test]
#[should_panic]
async fn peer_limit_zero_testnet() {
    let _init_guard = zebra_test::init();

    // This test should not require network access, because the connection limit is zero.

    let unreachable_inbound_service =
        service_fn(|_| async { unreachable!("inbound service should never be called") });

    let (_network, address_book) = init_with_peer_limit(
        0,
        unreachable_inbound_service,
        Network::new_default_testnet(),
        None,
        None,
    )
    .await;

    assert_eq!(
        address_book.lock().unwrap().peers().count(),
        0,
        "expected no peers in Testnet address book, but got: {:?}",
        address_book.lock().unwrap().address_metrics(Utc::now())
    );
}

/// Test that startup loads exactly the written cache into its connection candidates and address book.
#[tokio::test]
async fn written_peer_cache_is_automatically_read_on_startup() {
    let _init_guard = zebra_test::init();

    let peer_cache_dir =
        tempfile::tempdir().expect("creating a temporary cache directory should succeed");
    let config = Config {
        cache_dir: CacheDir::custom_path(peer_cache_dir.path()),
        // The disk cache must be the only source of initial peers.
        initial_mainnet_peers: IndexSet::new(),
        initial_testnet_peers: IndexSet::new(),
        ..Config::default()
    };
    let expected_peers: HashSet<PeerSocketAddr> = ["127.1.1.1:8233", "127.1.1.2:8233"]
        .into_iter()
        .map(|addr| addr.parse().expect("test peer addresses are valid"))
        .collect();

    // The persistent_mode_peer_cache integration test covers the background writer with a
    // real local peer. Here, write the cache directly: DNS seeds have no last-seen timestamp,
    // so finding seeds alone does not guarantee any cacheable peers.
    config
        .update_peer_cache(expected_peers.clone())
        .await
        .expect("writing the temporary peer cache should succeed");

    let (
        address_book,
        _bans_receiver,
        _address_book_updater,
        address_book_service,
        _address_metrics,
        _address_book_updater_task_handle,
    ) = AddressBookUpdater::spawn(&config, config.listen_addr);

    // Exercise the startup loader without opening sockets or handshaking with public peers.
    let (initial_peers, _) = select_initial_peers(&config, &address_book_service).await;
    assert_eq!(initial_peers, expected_peers);

    // The loader adds the peers to the address book before returning.
    let loaded_peers: HashSet<_> = address_book
        .lock()
        .expect("previous thread panicked while holding address book lock")
        .peers()
        .map(|peer| peer.addr)
        .collect();
    assert_eq!(loaded_peers, expected_peers);
}

#[test]
fn default_port_preference_requires_a_matching_network() {
    let preference = |port, network| {
        peer::PeerPreference::new(([127, 0, 0, 1], port), network).expect("valid peer port")
    };

    for (network, own, other) in [
        (Mainnet, 8233, 18233),
        (Network::new_default_testnet(), 18233, 8233),
    ] {
        let fallback = preference(9000, Some(network.clone()));
        assert!(preference(own, Some(network.clone())) < fallback);
        assert_eq!(preference(other, Some(network)), fallback);
        assert_eq!(preference(own, None), preference(9000, None));
    }
}

#[tokio::test]
async fn initial_peers_prefer_the_default_port_and_keep_fallbacks() {
    let _init_guard = zebra_test::init();

    for network in test_networks::public() {
        let peers = IndexSet::from(
            [8233, 18233, 9000, 8232, 18232].map(|port| format!("127.0.0.1:{port}")),
        );
        let mut config = Config {
            initial_mainnet_peers: peers.clone(),
            initial_testnet_peers: peers,
            cache_dir: CacheDir::disabled(),
            peerset_initial_target_size: 1,
            network,
            ..Config::default()
        };
        let (book, _bans, _changes, service, _metrics, _updater) =
            AddressBookUpdater::spawn(&config, config.listen_addr);

        let addr = |port| PeerSocketAddr::from(([127, 0, 0, 1], port));
        let preferred = addr(config.network.default_port());
        let (selected, _) = select_initial_peers(&config, &service).await;
        assert_eq!(selected, HashSet::from([preferred]));

        let valid = HashSet::from([addr(8233), addr(18233), addr(9000)]);
        {
            let book = book.lock().unwrap();
            assert_eq!(
                book.peers().map(|p| p.addr()).collect::<HashSet<_>>(),
                valid
            );
        }

        config.peerset_initial_target_size = 3;
        let (selected, _) = select_initial_peers(&config, &service).await;
        assert_eq!(selected, valid);
    }
}

#[tokio::test]
async fn configured_peer_keeps_its_slot_when_the_cache_has_enough_default_ports() {
    let _init_guard = zebra_test::init();

    for network in test_networks::public() {
        let cache = tempfile::tempdir().expect("a temporary peer cache can be created");
        let configured = "127.0.0.1:9000";
        let config = Config {
            initial_mainnet_peers: [configured.to_owned()].into(),
            initial_testnet_peers: [configured.to_owned()].into(),
            cache_dir: CacheDir::custom_path(cache.path()),
            peerset_initial_target_size: 2,
            network,
            ..Config::default()
        };
        let configured: PeerSocketAddr = configured.parse().expect("valid configured address");
        let default_port = config.network.default_port();
        let cached = HashSet::from([
            configured,
            PeerSocketAddr::from(([127, 0, 0, 2], default_port)),
            PeerSocketAddr::from(([127, 0, 0, 3], default_port)),
            PeerSocketAddr::from(([127, 0, 0, 4], 9000)),
        ]);
        config.update_peer_cache(cached.clone()).await.unwrap();
        let (book, _bans, _changes, service, _metrics, _updater) =
            AddressBookUpdater::spawn(&config, config.listen_addr);

        let (selected, _) = select_initial_peers(&config, &service).await;
        assert_eq!(selected.len(), 2);
        assert!(selected.contains(&configured));
        assert_eq!(
            selected.iter().filter(|p| p.port() == default_port).count(),
            1
        );
        assert_eq!(book.lock().unwrap().peers().count(), cached.len());

        let recent = PeerSocketAddr::from(([127, 0, 0, 5], 39000));
        config
            .write_peer_cache([recent].into(), Some(Default::default()))
            .await
            .unwrap();
        let (selected, _) = select_initial_peers(&config, &service).await;
        assert_eq!(selected, [configured, recent].into());
        assert_eq!(book.lock().unwrap().len(), cached.len() + 1);
    }
}

#[tokio::test(start_paused = true)]
async fn disconnected_crawler_preserves_peer_priority_at_startup_and_on_recovery() {
    let _init_guard = zebra_test::init();
    for network in test_networks::public() {
        for with_older in [false, true] {
            check_disconnected_dials(&network, true, with_older, 1).await;
        }
        for target in [1, 3] {
            check_disconnected_dials(&network, false, true, target).await;
        }
    }
}

async fn check_disconnected_dials(
    network: &Network,
    startup: bool,
    with_older: bool,
    target: usize,
) {
    let dir = tempfile::tempdir().unwrap();
    let seed = if startup {
        "127.0.0.1:39001"
    } else {
        "127.0.0.4:39001"
    };
    let config = Config {
        initial_mainnet_peers: [seed.to_owned()].into(),
        initial_testnet_peers: [seed.to_owned()].into(),
        cache_dir: CacheDir::custom_path(dir.path()),
        peerset_initial_target_size: target,
        network: network.clone(),
        ..Config::default()
    };
    let older = PeerSocketAddr::from(([127, 0, 0, 2], network.default_port()));
    let recent = PeerSocketAddr::from(([127, 0, 0, 3], 39000));
    let mut expected = vec![seed.parse().unwrap(), recent];
    if with_older {
        config.update_peer_cache([older].into()).await.unwrap();
        expected.push(older);
    }
    config
        .write_peer_cache([recent].into(), Some(Default::default()))
        .await
        .unwrap();

    let (_, _, changes, service, _, _task) = AddressBookUpdater::spawn(&config, config.listen_addr);
    let (dial_tx, mut dials) = mpsc::unbounded();
    let connector = service_fn(move |req: OutboundConnectorRequest| {
        dial_tx.unbounded_send(req.addr).unwrap();
        async move { Err::<DiscoveredPeer, BoxError>("test peer closed the connection".into()) }
    });
    let (tx, _rx) = mpsc::channel(4);
    let (mut demand_tx, demand_rx) = mpsc::channel(4);
    let initial = if startup {
        demand_tx.try_send(MorePeers).unwrap();
        add_initial_peers(
            config.clone(),
            connector.clone(),
            tx.clone(),
            service.clone(),
        )
        .await
        .unwrap()
    } else {
        // An empty address book makes the first crawl reload the seeds and cache.
        InitialConnections::empty()
    };
    let empty =
        service_fn(|_: Request| async { Err::<Response, BoxError>("no active peers".into()) });
    let (next, crawl) = crawler_services(service.clone(), empty);
    let crawler = tokio::spawn(crawl_and_dial(
        config, demand_tx, demand_rx, next, crawl, service, connector, tx, initial, changes,
    ));
    let attempts = tokio::time::timeout(
        Duration::from_secs(5),
        dials.by_ref().take(expected.len()).collect::<Vec<_>>(),
    )
    .await
    .unwrap();
    stop_crawler(crawler).await;
    assert_eq!(attempts, expected, "startup={startup}, target={target}");
}

/// Startup dials don't record attempts in the address book. After a re-add, the crawler must
/// still try untried cached peers before startup peers, and keep the startup peers eligible.
#[tokio::test(start_paused = true)]
async fn readded_startup_peers_wait_for_untried_peers_and_stay_eligible() {
    let _init_guard = zebra_test::init();
    for cached in [true, false] {
        check_startup_peer_retries(cached).await;
    }
}

async fn check_startup_peer_retries(cached: bool) {
    let dir = tempfile::tempdir().unwrap();
    let refused = PeerSocketAddr::from(([127, 0, 0, 1], 39001));
    let silent = PeerSocketAddr::from(([127, 0, 0, 2], 39001));
    let config = Config {
        initial_mainnet_peers: [refused, silent]
            .iter()
            .map(|addr| addr.remove_socket_addr_privacy().to_string())
            .collect(),
        cache_dir: CacheDir::custom_path(dir.path()),
        peerset_initial_target_size: 2,
        network: Mainnet,
        ..Config::default()
    };
    let limit = config.peerset_outbound_connection_limit();

    // Slow cached peers hold every outbound slot until after the re-add, so the crawler can't
    // dial the startup peers again first.
    let slow: Vec<_> = (1..=limit)
        .map(|i| PeerSocketAddr::from(([127, 0, 1, u8::try_from(i).unwrap()], 39000)))
        .collect();
    let untried = PeerSocketAddr::from(([127, 0, 2, 1], 39000));
    let mut expected = Vec::new();
    if cached {
        config
            .update_peer_cache(slow.iter().copied().collect())
            .await
            .unwrap();
        expected.extend(slow.iter().copied().chain([untried]));
    }
    expected.extend([refused, silent]);

    let (_, _, changes, service, _, _task) = AddressBookUpdater::spawn(&config, config.listen_addr);
    let (dial_tx, mut dials) = mpsc::unbounded();
    let connector = service_fn(move |req: OutboundConnectorRequest| {
        let _ = dial_tx.unbounded_send(req.addr);
        let tracker = req.connection_tracker;
        let addr = req.addr;
        async move {
            let _tracker = tracker;
            if addr == refused {
                return Err(std::io::Error::from(std::io::ErrorKind::ConnectionRefused).into());
            } else if addr == silent {
                futures::future::pending::<()>().await;
            } else if addr != untried {
                tokio::time::sleep(constants::MIN_INITIAL_PEER_RECOVERY_INTERVAL * 2).await;
            }
            Err::<DiscoveredPeer, BoxError>("test peer closed the connection".into())
        }
    });

    // Like `init()`, time out startup handshakes, so the silent peer fails with a timeout.
    let startup =
        tower::timeout::TimeoutLayer::new(constants::HANDSHAKE_TIMEOUT).layer(connector.clone());
    let (tx, _rx) = mpsc::channel(limit);
    let initial = add_initial_peers(config.clone(), startup, tx.clone(), service.clone())
        .await
        .unwrap();
    let startup_dials = [dials.next().await.unwrap(), dials.next().await.unwrap()];
    assert_eq!(
        HashSet::from(startup_dials),
        HashSet::from([refused, silent])
    );
    if cached {
        // Only the re-add loads this peer, so dialing it shows the re-add ran.
        let peers = slow.iter().copied().chain([untried]).collect();
        config.update_peer_cache(peers).await.unwrap();
    }

    let (demand_tx, demand_rx) = mpsc::channel(limit);
    let empty =
        service_fn(|_: Request| async { Err::<Response, BoxError>("no active peers".into()) });
    let (next, crawl) = crawler_services(service.clone(), empty);
    let crawler = tokio::spawn(crawl_and_dial(
        config, demand_tx, demand_rx, next, crawl, service, connector, tx, initial, changes,
    ));
    // Without other candidates, the crawler retries the startup peers before any re-add.
    let wait = if cached {
        constants::MIN_INITIAL_PEER_RECOVERY_INTERVAL * 3
    } else {
        constants::MIN_INITIAL_PEER_RECOVERY_INTERVAL / 2
    };
    let attempts = tokio::time::timeout(
        wait,
        dials.by_ref().take(expected.len()).collect::<Vec<_>>(),
    )
    .await
    .unwrap();
    stop_crawler(crawler).await;
    assert_eq!(attempts, expected, "cached={cached}");
}

/// Test the crawler with an outbound peer limit of zero peers, and a connector that panics.
#[tokio::test(start_paused = true)]
async fn crawler_peer_limit_zero_connect_panic() {
    let _init_guard = zebra_test::init();

    // This test does not require network access, because the outbound connector
    // and peer set are fake.

    let unreachable_outbound_connector = service_fn(|_| async {
        unreachable!("outbound connector should never be called with a zero peer limit")
    });

    let (_config, mut peerset_rx) =
        spawn_crawler_with_peer_limit(0, unreachable_outbound_connector).await;

    let peer_result = peerset_rx.try_recv();
    assert!(
        // `Err(TryRecvError::Empty)` means no peers are available and the channel is still open.
        // `Err(TryRecvError::Closed)` means the channel is closed.
        peer_result.is_err(),
        "unexpected peer when outbound limit is zero: {peer_result:?}",
    );
}

/// Test the crawler with an outbound peer limit of one peer, and a connector that always errors.
#[tokio::test(start_paused = true)]
async fn crawler_peer_limit_one_connect_error() {
    let _init_guard = zebra_test::init();

    // This test does not require network access, because the outbound connector
    // and peer set are fake.

    let error_outbound_connector =
        service_fn(|_| async { Err("test outbound connector always returns errors".into()) });

    let (_config, mut peerset_rx) =
        spawn_crawler_with_peer_limit(1, error_outbound_connector).await;

    let peer_result = peerset_rx.try_recv();
    assert!(
        // `Err(TryRecvError::Empty)` means no peers are available and the channel is still open.
        // `Err(TryRecvError::Closed)` means the channel is closed.
        peer_result.is_err(),
        "unexpected peer when all connections error: {peer_result:?}",
    );
}

/// Test the crawler with an outbound peer limit of one peer,
/// and a connector that returns success then disconnects the peer.
#[tokio::test(start_paused = true)]
async fn crawler_peer_limit_one_connect_ok_then_drop() {
    let _init_guard = zebra_test::init();

    // This test does not require network access, because the outbound connector
    // and peer set are fake.

    let success_disconnect_outbound_connector =
        service_fn(|req: OutboundConnectorRequest| async move {
            let OutboundConnectorRequest {
                addr,
                connection_tracker,
            } = req;

            let (fake_client, _harness) = ClientTestHarness::build().finish();

            // Fake the connection closing.
            std::mem::drop(connection_tracker);

            // Give the crawler time to get the message.
            tokio::task::yield_now().await;

            Ok((addr, fake_client))
        });

    let (config, mut peerset_rx) =
        spawn_crawler_with_peer_limit(1, success_disconnect_outbound_connector).await;

    let mut peer_count: usize = 0;
    loop {
        let peer_result = peerset_rx.try_recv();
        match peer_result {
            // A peer handshake succeeded.
            Ok(_peer_change) => peer_count += 1,
            // The channel is closed or there are no messages left in the channel.
            Err(_) => break,
        }
    }

    assert!(
        peer_count > config.peerset_outbound_connection_limit(),
        "unexpected number of peer connections {}, should be at least the limit of {}",
        peer_count,
        config.peerset_outbound_connection_limit(),
    );
}

/// Test the crawler with an outbound peer limit of one peer,
/// and a connector that returns success then holds the peer open.
#[tokio::test(start_paused = true)]
async fn crawler_peer_limit_one_connect_ok_stay_open() {
    let _init_guard = zebra_test::init();

    // This test does not require network access, because the outbound connector
    // and peer set are fake.

    let (peer_tracker_tx, mut peer_tracker_rx) = mpsc::unbounded();

    let success_stay_open_outbound_connector = service_fn(move |req: OutboundConnectorRequest| {
        let peer_tracker_tx = peer_tracker_tx.clone();
        async move {
            let OutboundConnectorRequest {
                addr,
                connection_tracker,
            } = req;

            let (fake_client, _harness) = ClientTestHarness::build().finish();

            // Make the connection staying open.
            peer_tracker_tx
                .unbounded_send(connection_tracker)
                .expect("unexpected error sending to unbounded channel");

            Ok((addr, fake_client))
        }
    });

    let (config, mut peerset_rx) =
        spawn_crawler_with_peer_limit(1, success_stay_open_outbound_connector).await;

    let mut peer_change_count: usize = 0;
    loop {
        let peer_change_result = peerset_rx.try_recv();
        match peer_change_result {
            // A peer handshake succeeded.
            Ok(_peer_change) => peer_change_count += 1,
            // The channel is closed or there are no messages left in the channel.
            Err(_) => break,
        }
    }

    let mut peer_tracker_count: usize = 0;
    loop {
        let peer_tracker_result = peer_tracker_rx.try_recv();
        match peer_tracker_result {
            // We held this peer tracker open until now.
            Ok(peer_tracker) => {
                std::mem::drop(peer_tracker);
                peer_tracker_count += 1;
            }

            // The channel is closed or there are no messages left in the channel.
            Err(_) => break,
        }
    }

    assert!(
        peer_change_count > 0,
        "expected successful peer connections"
    );
    assert_eq!(
        peer_tracker_count, peer_change_count,
        "expected one held tracker per successful peer connection",
    );

    assert!(
        peer_change_count <= config.peerset_outbound_connection_limit(),
        "unexpected number of peer changes {}, over limit of {}, had {} peer trackers",
        peer_change_count,
        config.peerset_outbound_connection_limit(),
        peer_tracker_count,
    );

    assert!(
        peer_tracker_count <= config.peerset_outbound_connection_limit(),
        "unexpected number of peer trackers {}, over limit of {}, had {} peer changes",
        peer_tracker_count,
        config.peerset_outbound_connection_limit(),
        peer_change_count,
    );
}

/// Test the crawler with the default outbound peer limit, and a connector that always errors.
#[tokio::test(start_paused = true)]
async fn crawler_peer_limit_default_connect_error() {
    let _init_guard = zebra_test::init();

    // This test does not require network access, because the outbound connector
    // and peer set are fake.

    let error_outbound_connector =
        service_fn(|_| async { Err("test outbound connector always returns errors".into()) });

    let (_config, mut peerset_rx) =
        spawn_crawler_with_peer_limit(None, error_outbound_connector).await;

    let peer_result = peerset_rx.try_recv();
    assert!(
        // `Err(TryRecvError::Empty)` means no peers are available and the channel is still open.
        // `Err(TryRecvError::Closed)` means the channel is closed.
        peer_result.is_err(),
        "unexpected peer when all connections error: {peer_result:?}",
    );
}

/// Test the crawler with the default outbound peer limit,
/// and a connector that returns success then disconnects the peer.
#[tokio::test(start_paused = true)]
async fn crawler_peer_limit_default_connect_ok_then_drop() {
    let _init_guard = zebra_test::init();

    // This test does not require network access, because the outbound connector
    // and peer set are fake.

    let success_disconnect_outbound_connector =
        service_fn(|req: OutboundConnectorRequest| async move {
            let OutboundConnectorRequest {
                addr,
                connection_tracker,
            } = req;

            let (fake_client, _harness) = ClientTestHarness::build().finish();

            // Fake the connection closing.
            std::mem::drop(connection_tracker);

            // Give the crawler time to get the message.
            tokio::task::yield_now().await;

            Ok((addr, fake_client))
        });

    // TODO: tweak the crawler timeouts and rate-limits so we get over the actual limit
    //       (currently, getting over the limit can take 30 seconds or more)
    let (config, mut peerset_rx) =
        spawn_crawler_with_peer_limit(15, success_disconnect_outbound_connector).await;

    let mut peer_count: usize = 0;
    loop {
        let peer_result = peerset_rx.try_recv();
        match peer_result {
            // A peer handshake succeeded.
            Ok(_peer_change) => peer_count += 1,
            // The channel is closed or there are no messages left in the channel.
            Err(_) => break,
        }
    }

    assert!(
        peer_count > config.peerset_outbound_connection_limit(),
        "unexpected number of peer connections {}, should be over the limit of {}",
        peer_count,
        config.peerset_outbound_connection_limit(),
    );
}

/// Test the crawler with the default outbound peer limit,
/// and a connector that returns success then holds the peer open.
#[tokio::test(start_paused = true)]
async fn crawler_peer_limit_default_connect_ok_stay_open() {
    let _init_guard = zebra_test::init();

    // This test does not require network access, because the outbound connector
    // and peer set are fake.

    let (peer_tracker_tx, mut peer_tracker_rx) = mpsc::unbounded();

    let success_stay_open_outbound_connector = service_fn(move |req: OutboundConnectorRequest| {
        let peer_tracker_tx = peer_tracker_tx.clone();
        async move {
            let OutboundConnectorRequest {
                addr,
                connection_tracker,
            } = req;

            let (fake_client, _harness) = ClientTestHarness::build().finish();

            // Make the connection staying open.
            peer_tracker_tx
                .unbounded_send(connection_tracker)
                .expect("unexpected error sending to unbounded channel");

            Ok((addr, fake_client))
        }
    });

    // The initial target size is multiplied by 1.5 to give the actual limit.
    let (config, mut peerset_rx) =
        spawn_crawler_with_peer_limit(None, success_stay_open_outbound_connector).await;

    let mut peer_change_count: usize = 0;
    loop {
        let peer_change_result = peerset_rx.try_recv();
        match peer_change_result {
            // A peer handshake succeeded.
            Ok(_peer_change) => peer_change_count += 1,
            // The channel is closed or there are no messages left in the channel.
            Err(_) => break,
        }
    }

    let mut peer_tracker_count: usize = 0;
    loop {
        let peer_tracker_result = peer_tracker_rx.try_recv();
        match peer_tracker_result {
            // We held this peer tracker open until now.
            Ok(peer_tracker) => {
                std::mem::drop(peer_tracker);
                peer_tracker_count += 1;
            }

            // The channel is closed or there are no messages left in the channel.
            Err(_) => break,
        }
    }

    assert!(
        peer_change_count > 0,
        "expected successful peer connections"
    );
    assert_eq!(
        peer_tracker_count, peer_change_count,
        "expected one held tracker per successful peer connection",
    );

    assert!(
        peer_change_count <= config.peerset_outbound_connection_limit(),
        "unexpected number of peer changes {}, over limit of {}, had {} peer trackers",
        peer_change_count,
        config.peerset_outbound_connection_limit(),
        peer_tracker_count,
    );

    assert!(
        peer_tracker_count <= config.peerset_outbound_connection_limit(),
        "unexpected number of peer trackers {}, over limit of {}, had {} peer changes",
        peer_tracker_count,
        config.peerset_outbound_connection_limit(),
        peer_change_count,
    );
}

/// Test that the crawler timer fills the peer set up to the outbound connection limit
/// using existing address book candidates, without any demand signals, and even when
/// crawls return no new addresses. Then test that it replaces dropped connections,
/// and doesn't dial over the limit once it is reached.
#[tokio::test(start_paused = true)]
async fn crawler_refills_spare_outbound_capacity_on_timer() {
    let _init_guard = zebra_test::init();

    // This test does not require network access, because the outbound connector
    // and peer set are fake.

    let config = Config {
        peerset_initial_target_size: 1,
        // Tick often enough that the crawler gets multiple chances to fill spare capacity.
        crawl_new_peer_interval: Duration::from_millis(200),
        ..Config::default()
    };

    let outbound_limit = config.peerset_outbound_connection_limit();

    let (
        address_book,
        _bans_receiver,
        address_book_updater,
        address_book_service,
        _address_metrics,
        _address_book_updater_guard,
    ) = AddressBookUpdater::spawn(&config, config.listen_addr);

    // Add enough candidates for the initial fill and the replacement dials.
    let candidate_count = outbound_limit * 2 + 1;
    for address_number in 0..candidate_count {
        let addr = SocketAddr::new(Ipv4Addr::new(127, 1, 1, address_number as _).into(), 1);
        let addr = MetaAddr::new_gossiped_meta_addr(
            addr.into(),
            PeerServices::NODE_NETWORK,
            DateTime32::now(),
        )
        .new_gossiped_change()
        .expect("created MetaAddr contains enough information to represent a gossiped address");

        address_book
            .lock()
            .expect("panic in previous thread while accessing the address book")
            .update(addr);
    }

    // A peer set whose crawl responses never contain any addresses,
    // so the crawler can only dial existing address book candidates.
    let empty_peer_set = service_fn(|req| async move {
        let rsp = match req {
            Request::Peers => Response::Peers(Vec::new()),
            _ => unreachable!("unexpected request: {:?}", req),
        };

        Ok(rsp)
    });

    let (peer_tracker_tx, mut peer_tracker_rx) = mpsc::unbounded();

    let success_stay_open_outbound_connector = service_fn(move |req: OutboundConnectorRequest| {
        let peer_tracker_tx = peer_tracker_tx.clone();
        async move {
            let OutboundConnectorRequest {
                addr,
                connection_tracker,
            } = req;

            let (fake_client, _harness) = ClientTestHarness::build().finish();

            // Make the connection stay open.
            peer_tracker_tx
                .unbounded_send(connection_tracker)
                .expect("unexpected error sending to unbounded channel");

            Ok((addr, fake_client))
        }
    });

    let (peerset_tx, mut peerset_rx) = mpsc::channel::<DiscoveredPeer>(candidate_count);
    // The demand channel starts empty: all dials must come from the crawler timer.
    let (demand_tx, demand_rx) = mpsc::channel::<MorePeers>(candidate_count);

    let (next_peer_service, crawl_service) =
        crawler_services(address_book_service.clone(), empty_peer_set);

    let crawl_task_handle = tokio::spawn(crawl_and_dial(
        config.clone(),
        demand_tx,
        demand_rx,
        next_peer_service,
        crawl_service,
        address_book_service,
        success_stay_open_outbound_connector,
        peerset_tx,
        InitialConnections::empty(),
        address_book_updater,
    ));

    // Let the crawler fill the peer set from the timer.
    tokio::time::sleep(CRAWLER_TEST_DURATION / 2).await;

    let mut initial_peer_count: usize = 0;
    while peerset_rx.try_recv().is_ok() {
        initial_peer_count += 1;
    }

    assert_eq!(
        initial_peer_count, outbound_limit,
        "expected the timer to fill the peer set to the outbound limit without demand",
    );

    // Hold the initial connections open, then drop some to make spare capacity.
    let mut peer_trackers: Vec<ConnectionTracker> = Vec::new();
    while let Ok(peer_tracker) = peer_tracker_rx.try_recv() {
        peer_trackers.push(peer_tracker);
    }
    assert_eq!(
        peer_trackers.len(),
        outbound_limit,
        "expected one held connection tracker per successful handshake",
    );

    let dropped_count = outbound_limit.div_ceil(2);
    for peer_tracker in peer_trackers.drain(..dropped_count) {
        std::mem::drop(peer_tracker);
    }

    // Let the crawler replace the dropped connections.
    tokio::time::sleep(CRAWLER_TEST_DURATION / 2).await;

    let mut replacement_peer_count: usize = 0;
    while peerset_rx.try_recv().is_ok() {
        replacement_peer_count += 1;
    }

    assert_eq!(
        replacement_peer_count, dropped_count,
        "expected the crawler to replace exactly the dropped connections, \
         without dialing over the limit",
    );

    stop_crawler(crawl_task_handle).await;
}

/// Test that a timer crawl which discovers a candidate does not also refresh initial peers.
#[tokio::test]
async fn crawler_does_not_readd_initial_peers_after_finding_candidates() {
    let _init_guard = zebra_test::init();

    let initial_addr: PeerSocketAddr = "127.1.1.1:8233".parse().unwrap();
    let discovered_addr: PeerSocketAddr = "127.1.1.2:8233".parse().unwrap();
    let config = Config {
        initial_mainnet_peers: [initial_addr.remove_socket_addr_privacy().to_string()].into(),
        cache_dir: CacheDir::disabled(),
        // Only the first timer tick should run during this test.
        crawl_new_peer_interval: CRAWLER_TEST_DURATION * 2,
        peerset_initial_target_size: 1,
        ..Config::default()
    };

    let (
        address_book,
        _bans_receiver,
        address_book_updater,
        address_book_service,
        _address_metrics,
        _address_book_updater_guard,
    ) = AddressBookUpdater::spawn(&config, config.listen_addr);

    let peer_set = service_fn(move |req| async move {
        match req {
            Request::Peers => Ok(Response::Peers(vec![MetaAddr::new_gossiped_meta_addr(
                discovered_addr,
                PeerServices::NODE_NETWORK,
                DateTime32::now(),
            )])),
            _ => unreachable!("unexpected request: {req:?}"),
        }
    });
    let (next_peer_service, crawl_service) =
        crawler_services(address_book_service.clone(), peer_set);
    let (outbound_connector, _dial_count, _peer_tracker_rx) = counting_connector(0);
    let channel_size = config.peerset_outbound_connection_limit() * 2;
    let (peerset_tx, mut peerset_rx) = mpsc::channel(channel_size);
    let (demand_tx, demand_rx) = mpsc::channel(channel_size);

    let crawl_task_handle = tokio::spawn(crawl_and_dial(
        config,
        demand_tx,
        demand_rx,
        next_peer_service,
        crawl_service,
        address_book_service,
        outbound_connector,
        peerset_tx,
        InitialConnections::empty(),
        address_book_updater,
    ));

    let (connected_addr, _client) = tokio::time::timeout(CRAWLER_TEST_DURATION, peerset_rx.next())
        .await
        .expect("the crawl discovers a peer and queues connection demand")
        .expect("the crawler holds the peer set sender");
    assert_eq!(connected_addr, discovered_addr);

    // Allow an incorrectly spawned refresh to finish resolving the literal initial address.
    tokio::time::sleep(CRAWLER_TEST_DURATION / 10).await;
    stop_crawler(crawl_task_handle).await;

    assert!(
        address_book
            .lock()
            .expect("no task panicked while holding the address book")
            .get(initial_addr)
            .is_none(),
        "a successful crawl should not trigger an initial peer refresh",
    );
}

/// Test that a crawler with no peers adds its initial peers to the address book,
/// and dials them.
#[tokio::test(start_paused = true)]
async fn crawler_dials_readded_initial_peers() {
    let _init_guard = zebra_test::init();

    // This test does not require network access, because the initial peers are IP addresses,
    // and the outbound connector and peer set are fake.

    const PEER_COUNT: usize = 2;

    let (outbound_connector, _dial_count, _peer_tracker_rx) = counting_connector(0);
    // Start with an empty address book, so the crawler can only dial re-added peers.
    // The crawl timer only ticks once during the test, so the dials must come from the
    // demand that the re-add queues.
    let (_address_book, mut peerset_rx, crawl_task_handle) = spawn_crawler_with_initial_peers(
        PEER_COUNT,
        false,
        CRAWLER_TEST_DURATION * 2,
        outbound_connector,
    )
    .await;

    let connected_peer = tokio::time::timeout(CRAWLER_TEST_DURATION, peerset_rx.next())
        .await
        .expect("crawler connects to a re-added initial peer before the timeout")
        .expect("crawler holds the peer set sender while it is running");

    assert!(
        initial_peer_addrs(PEER_COUNT).contains(&connected_peer.0),
        "expected a connection to an initial peer, got {:?}",
        connected_peer.0,
    );

    stop_crawler(crawl_task_handle).await;
}

/// Test that a crawler whose initial peers all failed adds them again, keeping their
/// reconnection delay, at most once every `MIN_INITIAL_PEER_RECOVERY_INTERVAL`.
#[tokio::test(start_paused = true)]
async fn crawler_readds_failed_initial_peers_at_most_once_per_interval() {
    let _init_guard = zebra_test::init();

    // This test does not require network access, because the initial peers are IP addresses,
    // and the outbound connector and peer set are fake.

    const PEER_COUNT: usize = 2;

    let (outbound_connector, dial_count, _peer_tracker_rx) = counting_connector(usize::MAX);
    let (address_book, _peerset_rx, crawl_task_handle) = spawn_crawler_with_initial_peers(
        PEER_COUNT,
        true,
        CRAWLER_TEST_CRAWL_NEW_PEER_INTERVAL,
        outbound_connector,
    )
    .await;

    // The address book uses `std::time::Instant`, which doesn't advance while tokio time is
    // paused, so the re-added peers stay within their reconnection delay for the whole test.
    while dial_count.load(Ordering::SeqCst) < PEER_COUNT {
        tokio::time::sleep(CRAWLER_TEST_CRAWL_NEW_PEER_INTERVAL).await;
    }
    tokio::time::sleep(CRAWLER_TEST_CRAWL_NEW_PEER_INTERVAL * 5).await;

    for peer in initial_peers_in_address_book(&address_book, PEER_COUNT) {
        let peer = peer.expect("initial peers stay in the address book");
        assert_eq!(
            peer.last_connection_state,
            PeerAddrState::NeverAttemptedGossiped,
            "expected a failed initial peer to be added again",
        );
        assert!(
            peer.last_failure().is_some(),
            "expected a re-added peer to keep its last failure time",
        );
    }

    // Fail the peers again, then check they are only added again after the interval.
    for addr in initial_peer_addrs(PEER_COUNT) {
        address_book
            .lock()
            .expect("panic in previous thread while accessing the address book")
            .update(MetaAddr::new_errored(addr, None));
    }

    tokio::time::sleep(constants::MIN_INITIAL_PEER_RECOVERY_INTERVAL / 2).await;
    for peer in initial_peers_in_address_book(&address_book, PEER_COUNT) {
        assert_eq!(
            peer.expect("initial peers stay in the address book")
                .last_connection_state,
            PeerAddrState::Failed,
            "expected no re-add before the interval",
        );
    }

    tokio::time::sleep(constants::MIN_INITIAL_PEER_RECOVERY_INTERVAL / 2).await;
    for peer in initial_peers_in_address_book(&address_book, PEER_COUNT) {
        assert_eq!(
            peer.expect("initial peers stay in the address book")
                .last_connection_state,
            PeerAddrState::NeverAttemptedGossiped,
            "expected a re-add after the interval",
        );
    }

    assert_eq!(
        dial_count.load(Ordering::SeqCst),
        PEER_COUNT,
        "expected no dials within the reconnection delay",
    );

    stop_crawler(crawl_task_handle).await;
}

/// Test that the crawler doesn't add the initial peers again while it has an open
/// outbound connection, even if it has no other candidates.
#[tokio::test(start_paused = true)]
async fn crawler_does_not_readd_initial_peers_while_connected() {
    let _init_guard = zebra_test::init();

    // This test does not require network access, because the initial peers are IP addresses,
    // and the outbound connector and peer set are fake.

    const PEER_COUNT: usize = 2;

    // The first dial fails, so the crawler is left with one connection and one failed peer.
    let (outbound_connector, dial_count, _peer_tracker_rx) = counting_connector(1);
    let (address_book, mut peerset_rx, crawl_task_handle) = spawn_crawler_with_initial_peers(
        PEER_COUNT,
        true,
        CRAWLER_TEST_CRAWL_NEW_PEER_INTERVAL,
        outbound_connector,
    )
    .await;

    tokio::time::sleep(constants::MIN_INITIAL_PEER_RECOVERY_INTERVAL * 2).await;

    assert_eq!(dial_count.load(Ordering::SeqCst), PEER_COUNT);
    assert!(
        peerset_rx.try_recv().is_ok(),
        "expected one peer connection"
    );
    let failed_peers = initial_peers_in_address_book(&address_book, PEER_COUNT)
        .into_iter()
        .flatten()
        .filter(|peer| peer.last_connection_state == PeerAddrState::Failed)
        .count();
    assert_eq!(
        failed_peers, 1,
        "expected the failed initial peer to stay failed while an outbound connection is open",
    );

    stop_crawler(crawl_task_handle).await;
}

/// Test that re-adding the initial peers doesn't add a banned initial peer.
#[tokio::test(start_paused = true)]
async fn crawler_does_not_readd_banned_initial_peers() {
    let _init_guard = zebra_test::init();

    // This test does not require network access, because the initial peers are IP addresses,
    // and the outbound connector and peer set are fake.

    const PEER_COUNT: usize = 1;

    let (outbound_connector, dial_count, _peer_tracker_rx) = counting_connector(usize::MAX);
    let (address_book, _peerset_rx, crawl_task_handle) = spawn_crawler_with_initial_peers(
        PEER_COUNT,
        true,
        CRAWLER_TEST_CRAWL_NEW_PEER_INTERVAL,
        outbound_connector,
    )
    .await;

    // Wait for the first dial to fail, then ban the peer.
    while dial_count.load(Ordering::SeqCst) < PEER_COUNT {
        tokio::time::sleep(CRAWLER_TEST_CRAWL_NEW_PEER_INTERVAL).await;
    }
    for addr in initial_peer_addrs(PEER_COUNT) {
        address_book
            .lock()
            .expect("panic in previous thread while accessing the address book")
            .update(MetaAddr::new_misbehavior(
                addr,
                constants::MAX_PEER_MISBEHAVIOR_SCORE,
                "test ban",
            ));
    }

    tokio::time::sleep(constants::MIN_INITIAL_PEER_RECOVERY_INTERVAL * 2).await;

    assert!(
        initial_peers_in_address_book(&address_book, PEER_COUNT)
            .iter()
            .all(Option::is_none),
        "expected a banned initial peer to stay out of the address book",
    );

    stop_crawler(crawl_task_handle).await;
}

/// Test that the crawler still re-adds failed initial peers after
/// `MIN_INITIAL_PEER_RECOVERY_INTERVAL` when it has no established outbound connections
/// and is stuck dialing unreachable gossiped peers (`ready_candidates > 0` and
/// `in_flight_dials > 0`).
#[tokio::test(start_paused = true)]
async fn crawler_readds_failed_initial_peers_while_stuck_with_unreachable_gossiped_peers() {
    let _init_guard = zebra_test::init();

    const PEER_COUNT: usize = 2;
    const UNREACHABLE_GOSSIPED_PEERS: u8 = 20;

    let initial_addrs = initial_peer_addrs(PEER_COUNT);
    let initial_dials = Arc::new(AtomicUsize::new(0));
    let release_initial_failures = Arc::new(tokio::sync::Notify::new());
    let outbound_connector = {
        let initial_addrs = initial_addrs.clone();
        let initial_dials = initial_dials.clone();
        let release_initial_failures = release_initial_failures.clone();
        service_fn(move |req: OutboundConnectorRequest| {
            let is_initial = initial_addrs.contains(&req.addr);
            let initial_dials = initial_dials.clone();
            let release_initial_failures = release_initial_failures.clone();
            let _tracker = req.connection_tracker;
            async move {
                let _tracker = _tracker;
                if is_initial {
                    initial_dials.fetch_add(1, Ordering::SeqCst);
                    release_initial_failures.notified().await;
                    return Err::<(PeerSocketAddr, peer::Client), BoxError>(
                        "test initial peer rejected connection".into(),
                    );
                }

                // Simulate slow-timeout unreachable gossiped peers while holding the
                // connection tracker so reserved outbound slots and remaining ready
                // gossiped candidates stay non-zero across timer crawls.
                tokio::time::sleep(constants::MIN_INITIAL_PEER_RECOVERY_INTERVAL * 2).await;
                Err("test gossiped peer timed out".into())
            }
        })
    };

    let (address_book, _peerset_rx, crawl_task_handle) = spawn_crawler_with_initial_peers(
        PEER_COUNT,
        true,
        CRAWLER_TEST_CRAWL_NEW_PEER_INTERVAL,
        outbound_connector,
    )
    .await;

    // Wait for both initial dials to start before inserting gossiped peers, so the
    // initial peers are dialed first and enter `Failed` while gossiped peers remain ready.
    while initial_dials.load(Ordering::SeqCst) < PEER_COUNT {
        tokio::time::sleep(CRAWLER_TEST_CRAWL_NEW_PEER_INTERVAL).await;
    }

    {
        let mut book = address_book
            .lock()
            .expect("panic in previous thread while accessing the address book");
        let now = zebra_chain::serialization::DateTime32::now();
        for i in 1..=UNREACHABLE_GOSSIPED_PEERS {
            let addr: PeerSocketAddr =
                SocketAddr::new(Ipv4Addr::new(127, 1, 2, i).into(), 55894).into();
            book.update(
                MetaAddr::new_gossiped_meta_addr(addr, PeerServices::NODE_NETWORK, now)
                    .new_gossiped_change()
                    .expect("gossiped peer has services"),
            );
        }
    }
    release_initial_failures.notify_waiters();

    // Before the recovery interval elapses, the failed initial peers stay Failed
    // because gossiped candidates are still ready and being dialed.
    tokio::time::sleep(constants::MIN_INITIAL_PEER_RECOVERY_INTERVAL / 2).await;
    let ready_before_recovery = address_book
        .lock()
        .expect("panic in previous thread while accessing the address book")
        .reconnection_peers(std::time::Instant::now(), chrono::Utc::now())
        .count();
    assert!(
        ready_before_recovery > 0,
        "expected ready gossiped candidates to remain before recovery",
    );
    for peer in initial_peers_in_address_book(&address_book, PEER_COUNT) {
        assert_eq!(
            peer.expect("initial peers stay in the address book")
                .last_connection_state,
            PeerAddrState::Failed,
            "expected no re-add while gossiped peers are still ready before the recovery interval",
        );
    }

    // Once the node has remained without any established outbound connection for
    // `MIN_INITIAL_PEER_RECOVERY_INTERVAL`, the crawler must re-add initial peers
    // even though unreachable gossiped peers are still pending and ready.
    tokio::time::sleep(
        constants::MIN_INITIAL_PEER_RECOVERY_INTERVAL + CRAWLER_TEST_CRAWL_NEW_PEER_INTERVAL,
    )
    .await;
    let ready_at_recovery = address_book
        .lock()
        .expect("panic in previous thread while accessing the address book")
        .reconnection_peers(std::time::Instant::now(), chrono::Utc::now())
        .count();
    assert!(
        ready_at_recovery > 0,
        "expected ready gossiped candidates to remain when recovery triggered",
    );
    for peer in initial_peers_in_address_book(&address_book, PEER_COUNT) {
        let peer = peer.expect("initial peers stay in the address book");
        assert_eq!(
            peer.last_connection_state,
            PeerAddrState::NeverAttemptedGossiped,
            "expected failed initial peers to be re-added after being stuck disconnected",
        );
        assert!(
            peer.last_failure().is_some(),
            "expected a re-added peer to keep its last failure time",
        );
    }

    stop_crawler(crawl_task_handle).await;
}

/// Test that recovered initial peers are dialed directly ahead of untried gossiped
/// peers when spare outbound capacity is available after `MIN_INITIAL_PEER_RECOVERY_INTERVAL`.
#[tokio::test(start_paused = true)]
async fn crawler_dials_recovered_initial_peers_ahead_of_untried_gossiped_peers() {
    let _init_guard = zebra_test::init();

    const PEER_COUNT: usize = 2;
    const UNREACHABLE_GOSSIPED_PEERS: u8 = 100;

    let initial_addrs = initial_peer_addrs(PEER_COUNT);
    let initial_dials = Arc::new(AtomicUsize::new(0));
    let gossip_dials = Arc::new(AtomicUsize::new(0));
    let outbound_connector = {
        let initial_addrs = initial_addrs.clone();
        let initial_dials = initial_dials.clone();
        let gossip_dials = gossip_dials.clone();
        service_fn(move |req: OutboundConnectorRequest| {
            let is_initial = initial_addrs.contains(&req.addr);
            let initial_dials = initial_dials.clone();
            let gossip_dials = gossip_dials.clone();
            let _tracker = req.connection_tracker;
            async move {
                let _tracker = _tracker;
                if is_initial {
                    initial_dials.fetch_add(1, Ordering::SeqCst);
                    return Err::<(PeerSocketAddr, peer::Client), BoxError>(
                        "test initial peer rejected connection".into(),
                    );
                }

                // Hold 4 of the 6 outbound slots across recovery, and let the other 2
                // slots turn over every 30s so a slot frees up right after recovery while
                // many untried gossiped peers remain ready in the address book.
                let dial_num = gossip_dials.fetch_add(1, Ordering::SeqCst);
                if dial_num < 4 {
                    tokio::time::sleep(constants::MIN_INITIAL_PEER_RECOVERY_INTERVAL * 2).await;
                } else {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
                Err("test gossiped peer timed out".into())
            }
        })
    };

    // Start without initial peers in the address book so they are immediately eligible
    // once recovery adds them, while untried gossiped peers with recent timestamps
    // would otherwise sort ahead of them in `MetaAddr::cmp`.
    let (address_book, _peerset_rx, crawl_task_handle) = spawn_crawler_with_initial_peers(
        PEER_COUNT,
        false,
        CRAWLER_TEST_CRAWL_NEW_PEER_INTERVAL,
        outbound_connector,
    )
    .await;

    {
        let mut book = address_book
            .lock()
            .expect("panic in previous thread while accessing the address book");
        let now = zebra_chain::serialization::DateTime32::now();
        for i in 1..=UNREACHABLE_GOSSIPED_PEERS {
            let addr: PeerSocketAddr =
                SocketAddr::new(Ipv4Addr::new(127, 1, 2, i).into(), 55894).into();
            book.update(
                MetaAddr::new_gossiped_meta_addr(addr, PeerServices::NODE_NETWORK, now)
                    .new_gossiped_change()
                    .expect("gossiped peer has services"),
            );
        }
    }

    tokio::time::sleep(constants::MIN_INITIAL_PEER_RECOVERY_INTERVAL + Duration::from_secs(60))
        .await;

    let remaining_ready_gossip = address_book
        .lock()
        .expect("panic in previous thread while accessing the address book")
        .reconnection_peers(std::time::Instant::now(), chrono::Utc::now())
        .filter(|peer| !initial_addrs.contains(&peer.addr))
        .count();
    assert!(
        remaining_ready_gossip > 0,
        "expected untried gossiped peers to still be ready in the address book",
    );
    assert_eq!(
        initial_dials.load(Ordering::SeqCst),
        PEER_COUNT,
        "expected recovered initial peers to be dialed directly ahead of untried gossip",
    );

    stop_crawler(crawl_task_handle).await;
}

/// Test that the crawler does not re-add failed initial peers when one outbound connection
/// is established and another dial task is still unfinished after dropping its tracker.
#[tokio::test(start_paused = true)]
async fn crawler_does_not_readd_initial_peers_while_connected_with_pending_dial() {
    let _init_guard = zebra_test::init();

    const PEER_COUNT: usize = 2;

    let initial_addrs = initial_peer_addrs(PEER_COUNT);
    let initial_dials = Arc::new(AtomicUsize::new(0));
    let (peer_tracker_tx, _peer_tracker_rx) = mpsc::unbounded();
    let outbound_connector = {
        let initial_addrs = initial_addrs.clone();
        let initial_dials = initial_dials.clone();
        service_fn(move |req: OutboundConnectorRequest| {
            let is_initial = initial_addrs.contains(&req.addr);
            let initial_dials = initial_dials.clone();
            let peer_tracker_tx = peer_tracker_tx.clone();
            if !is_initial {
                // Drop the tracker before returning an error after a delay, matching a
                // failed dial whose tracker was dropped while the task is still finishing.
                drop(req.connection_tracker);
                return async move {
                    tokio::time::sleep(constants::MIN_INITIAL_PEER_RECOVERY_INTERVAL * 2).await;
                    Err::<(PeerSocketAddr, peer::Client), BoxError>(
                        "test gossiped peer failed after dropping tracker".into(),
                    )
                }
                .boxed();
            }

            let dial_index = initial_dials.fetch_add(1, Ordering::SeqCst);
            let mut connection_tracker = req.connection_tracker;
            async move {
                if dial_index == 0 {
                    return Err::<(PeerSocketAddr, peer::Client), BoxError>(
                        "test first initial peer failed".into(),
                    );
                }

                let (fake_client, _harness) = ClientTestHarness::build().finish();
                connection_tracker.mark_open();
                peer_tracker_tx
                    .unbounded_send(connection_tracker)
                    .expect("unexpected error sending to unbounded channel");
                Ok((req.addr, fake_client))
            }
            .boxed()
        })
    };

    let (address_book, mut peerset_rx, crawl_task_handle) = spawn_crawler_with_initial_peers(
        PEER_COUNT,
        true,
        CRAWLER_TEST_CRAWL_NEW_PEER_INTERVAL,
        outbound_connector,
    )
    .await;

    // Add one gossiped peer so `ready_candidates` becomes 0 once it is dialed while
    // its task remains unfinished after dropping its tracker.
    {
        let mut book = address_book
            .lock()
            .expect("panic in previous thread while accessing the address book");
        let addr: PeerSocketAddr =
            SocketAddr::new(Ipv4Addr::new(127, 1, 2, 1).into(), 55894).into();
        book.update(
            MetaAddr::new_gossiped_meta_addr(
                addr,
                PeerServices::NODE_NETWORK,
                zebra_chain::serialization::DateTime32::now(),
            )
            .new_gossiped_change()
            .expect("gossiped peer has services"),
        );
    }

    tokio::time::sleep(constants::MIN_INITIAL_PEER_RECOVERY_INTERVAL * 2).await;

    assert!(
        peerset_rx.try_recv().is_ok(),
        "expected one established outbound peer connection",
    );
    let failed_peers = initial_peers_in_address_book(&address_book, PEER_COUNT)
        .into_iter()
        .flatten()
        .filter(|peer| peer.last_connection_state == PeerAddrState::Failed)
        .count();
    assert_eq!(
        failed_peers, 1,
        "expected the failed initial peer to stay failed while an outbound connection is open",
    );

    stop_crawler(crawl_task_handle).await;
}

/// Returns a fake outbound connector that fails its first `fail_first` dials, then connects
/// and keeps each connection open, the dial count, and a receiver for the open connections.
fn counting_connector(
    fail_first: usize,
) -> (
    impl Service<
            OutboundConnectorRequest,
            Response = (PeerSocketAddr, peer::Client),
            Error = BoxError,
            Future: Send,
        > + Clone
        + Send
        + 'static,
    Arc<AtomicUsize>,
    mpsc::UnboundedReceiver<ConnectionTracker>,
) {
    let dial_count = Arc::new(AtomicUsize::new(0));
    let (peer_tracker_tx, peer_tracker_rx) = mpsc::unbounded();

    let outbound_connector = {
        let dial_count = dial_count.clone();
        service_fn(move |req: OutboundConnectorRequest| {
            let previous_dials = dial_count.fetch_add(1, Ordering::SeqCst);
            let peer_tracker_tx = peer_tracker_tx.clone();
            async move {
                if previous_dials < fail_first {
                    return Err("test outbound connector fails the first dials".into());
                }

                let (fake_client, _harness) = ClientTestHarness::build().finish();

                // Mark the connection as established and keep it open.
                let mut connection_tracker = req.connection_tracker;
                connection_tracker.mark_open();
                peer_tracker_tx
                    .unbounded_send(connection_tracker)
                    .expect("unexpected error sending to unbounded channel");

                Ok((req.addr, fake_client))
            }
        })
    };

    (outbound_connector, dial_count, peer_tracker_rx)
}

/// Returns the initial peer addresses used by [`spawn_crawler_with_initial_peers`].
fn initial_peer_addrs(peer_count: usize) -> HashSet<PeerSocketAddr> {
    (0..peer_count)
        .map(|address_number| {
            let address_number = u8::try_from(address_number).expect("tests use a few peers");
            SocketAddr::new(Ipv4Addr::new(127, 1, 1, address_number).into(), 1).into()
        })
        .collect()
}

/// Returns the address book entries for the addresses in [`initial_peer_addrs`].
fn initial_peers_in_address_book(
    address_book: &std::sync::Mutex<AddressBook>,
    peer_count: usize,
) -> Vec<Option<MetaAddr>> {
    let mut address_book = address_book
        .lock()
        .expect("panic in previous thread while accessing the address book");

    initial_peer_addrs(peer_count)
        .into_iter()
        .map(|addr| address_book.get(addr))
        .collect()
}

/// Starts a crawler configured with `peer_count` initial peers and no other peers,
/// using `crawl_new_peer_interval`.
///
/// If `add_to_address_book` is true, adds the initial peers to the address book like startup
/// does, so the crawler dials them as new candidates before any re-add.
///
/// Returns the address book, the peer set receiver, and the crawler task.
async fn spawn_crawler_with_initial_peers<C>(
    peer_count: usize,
    add_to_address_book: bool,
    crawl_new_peer_interval: Duration,
    outbound_connector: C,
) -> (
    Arc<std::sync::Mutex<AddressBook>>,
    mpsc::Receiver<DiscoveredPeer>,
    JoinHandle<Result<(), BoxError>>,
)
where
    C: Service<
            OutboundConnectorRequest,
            Response = (PeerSocketAddr, peer::Client),
            Error = BoxError,
        > + Clone
        + Send
        + 'static,
    C::Future: Send + 'static,
{
    // This address isn't actually bound - it just gets passed to the address book.
    let unused_v4 = "0.0.0.0:0".parse().unwrap();

    let config = Config {
        initial_mainnet_peers: initial_peer_addrs(peer_count)
            .iter()
            .map(|addr| addr.remove_socket_addr_privacy().to_string())
            .collect(),
        // We want exactly the above list of peers, without any cached peers.
        cache_dir: CacheDir::disabled(),
        network: Network::Mainnet,
        listen_addr: unused_v4,
        peerset_initial_target_size: peer_count,
        crawl_new_peer_interval,
        ..Config::default()
    };

    let (
        address_book,
        _bans_receiver,
        address_book_updater,
        address_book_service,
        _address_metrics,
        _address_book_updater_guard,
    ) = AddressBookUpdater::spawn(&config, unused_v4);

    if add_to_address_book {
        let (initial_peers, _) = select_initial_peers(&config, &address_book_service).await;
        assert_eq!(initial_peers.len(), peer_count);
    }

    // A peer set with no peers to crawl. Any crawl response, even an empty one, queues
    // demand, so fail the crawl like a peer set with no ready peers does.
    let empty_peer_set = service_fn(|req| async move {
        match req {
            Request::Peers => Err::<Response, BoxError>("test peer set has no peers".into()),
            _ => unreachable!("unexpected request: {:?}", req),
        }
    });

    // Leave room for every connection and failed dial demand signal.
    let channel_size = config.peerset_outbound_connection_limit() * 2;
    let (peerset_tx, peerset_rx) = mpsc::channel::<DiscoveredPeer>(channel_size);
    let (demand_tx, demand_rx) = mpsc::channel::<MorePeers>(channel_size);

    let (next_peer_service, crawl_service) =
        crawler_services(address_book_service.clone(), empty_peer_set);

    let crawl_task_handle = tokio::spawn(crawl_and_dial(
        config,
        demand_tx,
        demand_rx,
        next_peer_service,
        crawl_service,
        address_book_service,
        outbound_connector,
        peerset_tx,
        InitialConnections::empty(),
        address_book_updater,
    ));

    (address_book, peerset_rx, crawl_task_handle)
}

/// Stops the crawler task, and checks it didn't panic or return an error.
async fn stop_crawler(crawl_task_handle: JoinHandle<Result<(), BoxError>>) {
    crawl_task_handle.abort();
    tokio::task::yield_now().await;

    let crawl_result = crawl_task_handle.now_or_never();
    assert!(
        crawl_result.is_none() || matches!(crawl_result, Some(Err(ref e)) if e.is_cancelled()),
        "unexpected error or panic in peer crawler task: {crawl_result:?}",
    );
}

/// Test the listener with an inbound peer limit of zero peers, and a handshaker that panics.
#[tokio::test]
async fn listener_peer_limit_zero_handshake_panic() {
    let _init_guard = zebra_test::init();

    // This test requires an IPv4 network stack with 127.0.0.1 as localhost.
    // The listener can stop before a panicking handshake task reports its panic, so also record
    // whether the handshaker was called.
    let handshaker_called = Arc::new(AtomicBool::new(false));
    let called = handshaker_called.clone();
    let unreachable_inbound_handshaker = service_fn(move |_| {
        called.store(true, Ordering::SeqCst);
        async { unreachable!("inbound handshaker should never be called with a zero peer limit") }
    });

    let (_config, mut peerset_rx) =
        spawn_inbound_listener_with_peer_limit(0, None, unreachable_inbound_handshaker).await;

    let peer_result = peerset_rx.try_recv();
    assert!(
        // `Err(TryRecvError::Empty)` means no peers are available and the channel is still open.
        // `Err(TryRecvError::Closed)` means the channel is closed.
        peer_result.is_err(),
        "unexpected peer when inbound limit is zero: {peer_result:?}",
    );
    assert!(
        !handshaker_called.load(Ordering::SeqCst),
        "inbound handshaker was called with a zero peer limit",
    );
}

/// Test the listener with an inbound peer limit of one peer, and a handshaker that always errors.
#[tokio::test]
async fn listener_peer_limit_one_handshake_error() {
    let _init_guard = zebra_test::init();

    // This test requires an IPv4 network stack with 127.0.0.1 as localhost.
    let error_inbound_handshaker =
        service_fn(|_| async { Err("test inbound handshaker always returns errors".into()) });

    let (_config, mut peerset_rx) =
        spawn_inbound_listener_with_peer_limit(1, None, error_inbound_handshaker).await;

    let peer_result = peerset_rx.try_recv();
    assert!(
        // `Err(TryRecvError::Empty)` means no peers are available and the channel is still open.
        // `Err(TryRecvError::Closed)` means the channel is closed.
        peer_result.is_err(),
        "unexpected peer when all handshakes error: {peer_result:?}",
    );
}

/// Test the listener with an inbound peer limit of one peer,
/// and a handshaker that returns success then disconnects the peer.
#[tokio::test]
async fn listener_peer_limit_one_handshake_ok_then_drop() {
    let _init_guard = zebra_test::init();

    // This test requires an IPv4 network stack with 127.0.0.1 as localhost.
    let success_disconnect_inbound_handshaker =
        service_fn(|req: HandshakeRequest<TcpStream>| async move {
            let HandshakeRequest {
                data_stream: tcp_stream,
                connected_addr: _,
                connection_tracker,
            } = req;

            let (fake_client, _harness) = ClientTestHarness::build().finish();

            // Actually close the connection.
            std::mem::drop(connection_tracker);
            std::mem::drop(tcp_stream);

            Ok(fake_client)
        });

    let (config, mut peerset_rx) = spawn_inbound_listener_with_peer_limit(
        1,
        usize::MAX,
        success_disconnect_inbound_handshaker,
    )
    .await;

    let mut peer_count: usize = 0;
    loop {
        let peer_result = peerset_rx.try_recv();
        match peer_result {
            // A peer handshake succeeded.
            Ok(_peer_change) => peer_count += 1,
            // The channel is closed or there are no messages left in the channel.
            Err(_) => break,
        }
    }

    assert!(
        peer_count > config.peerset_inbound_connection_limit(),
        "unexpected number of peer connections {}, should be over the limit of {}",
        peer_count,
        config.peerset_inbound_connection_limit(),
    );
}

/// Test the listener with an inbound peer limit of one peer,
/// and a handshaker that returns success then holds the peer open.
#[tokio::test]
async fn listener_peer_limit_one_handshake_ok_stay_open() {
    let _init_guard = zebra_test::init();

    // This test requires an IPv4 network stack with 127.0.0.1 as localhost.
    let (peer_tracker_tx, mut peer_tracker_rx) = mpsc::unbounded();

    let success_stay_open_inbound_handshaker =
        service_fn(move |req: HandshakeRequest<TcpStream>| {
            let peer_tracker_tx = peer_tracker_tx.clone();
            async move {
                let HandshakeRequest {
                    data_stream: mut tcp_stream,
                    connected_addr: _,
                    connection_tracker,
                } = req;

                let (fake_client, _harness) = ClientTestHarness::build().finish();

                // Signal acceptance without closing the connection.
                tcp_stream.write_all(&[0]).await.expect("test peer is open");

                // Make the connection staying open.
                peer_tracker_tx
                    .unbounded_send((tcp_stream, connection_tracker))
                    .expect("unexpected error sending to unbounded channel");

                Ok(fake_client)
            }
        });

    let (config, mut peerset_rx) =
        spawn_inbound_listener_with_peer_limit(1, None, success_stay_open_inbound_handshaker).await;

    let mut peer_change_count: usize = 0;
    loop {
        let peer_change_result = peerset_rx.try_recv();
        match peer_change_result {
            // A peer handshake succeeded.
            Ok(_peer_change) => peer_change_count += 1,
            // The channel is closed or there are no messages left in the channel.
            Err(_) => break,
        }
    }

    let mut peer_tracker_count: usize = 0;
    loop {
        let peer_tracker_result = peer_tracker_rx.try_recv();
        match peer_tracker_result {
            // We held this peer connection and tracker open until now.
            Ok((peer_connection, peer_tracker)) => {
                std::mem::drop(peer_connection);
                std::mem::drop(peer_tracker);
                peer_tracker_count += 1;
            }

            // The channel is closed or there are no messages left in the channel.
            Err(_) => break,
        }
    }

    assert!(
        peer_change_count <= config.peerset_inbound_connection_limit(),
        "unexpected number of peer changes {}, over limit of {}, had {} peer trackers",
        peer_change_count,
        config.peerset_inbound_connection_limit(),
        peer_tracker_count,
    );

    assert!(
        peer_tracker_count <= config.peerset_inbound_connection_limit(),
        "unexpected number of peer trackers {}, over limit of {}, had {} peer changes",
        peer_tracker_count,
        config.peerset_inbound_connection_limit(),
        peer_change_count,
    );
}

/// Test the listener reserves one inbound slot for a configured zcashd-compat peer,
/// matching native and IPv4-mapped address representations canonically.
#[tokio::test]
async fn listener_reserves_one_zcashd_compat_inbound_slot() {
    let _init_guard = zebra_test::init();

    // This test requires an IPv4 network stack with 127.0.0.1 as localhost.
    let public_ip = Ipv4Addr::LOCALHOST;
    let zcashd_compat_ip = Ipv4Addr::new(127, 0, 0, 2);
    let (peer_tracker_tx, mut peer_tracker_rx) = mpsc::unbounded();

    let success_stay_open_inbound_handshaker =
        service_fn(move |req: HandshakeRequest<TcpStream>| {
            let peer_tracker_tx = peer_tracker_tx.clone();
            async move {
                let HandshakeRequest {
                    data_stream: tcp_stream,
                    connected_addr,
                    connection_tracker,
                } = req;

                let ConnectedAddr::InboundDirect { addr } = connected_addr else {
                    unreachable!("inbound listener handshakes use inbound direct addresses");
                };

                let (fake_client, _harness) = ClientTestHarness::build()
                    .with_connected_addr(connected_addr)
                    .finish();

                peer_tracker_tx
                    .unbounded_send((addr.ip(), tcp_stream, connection_tracker))
                    .expect("unexpected error sending to unbounded channel");

                Ok(fake_client)
            }
        });

    let mut config = Config {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        peerset_initial_target_size: 1,
        max_connections_per_ip: usize::MAX,
        ..Config::default()
    };
    let (tcp_listener, listen_addr) = open_listener(&config.clone()).await;
    config.listen_addr = listen_addr;

    // One inbound slot is reserved for the zcashd-compat peer, the rest are public.
    let inbound_limit = config.peerset_inbound_connection_limit();
    let public_limit = inbound_limit - 1;

    let (peerset_tx, mut peerset_rx) = mpsc::channel::<DiscoveredPeer>(inbound_limit * 2);
    let (_bans_tx, bans_rx) = tokio::sync::watch::channel(Default::default());

    let listen_fut = accept_inbound_connections(
        config.clone(),
        tcp_listener,
        MIN_INBOUND_PEER_CONNECTION_INTERVAL_FOR_TESTS,
        success_stay_open_inbound_handshaker,
        peerset_tx,
        bans_rx,
        vec![IpAddr::V6(zcashd_compat_ip.to_ipv6_mapped())],
    );
    let listen_task_handle = tokio::spawn(listen_fut);

    // Open one more public connection than the public slots, and two zcashd-compat
    // connections for the single reserved slot.
    let mut connections = Vec::new();
    for _ in 0..=public_limit {
        connections.push(connect_from(public_ip, listen_addr).await);
    }
    connections.push(connect_from(zcashd_compat_ip, listen_addr).await);
    connections.push(connect_from(zcashd_compat_ip, listen_addr).await);

    tokio::time::sleep(ZCASHD_COMPAT_LISTENER_TEST_DURATION).await;

    listen_task_handle.abort();
    tokio::task::yield_now().await;
    assert_listener_task_cancelled(listen_task_handle);

    let accepted_ips = drain_accepted_inbound_ips(&mut peer_tracker_rx);
    let peer_change_count = drain_discovered_peers(&mut peerset_rx);

    assert_eq!(
        peer_change_count, inbound_limit,
        "accepted connections must stay within the total inbound limit"
    );
    assert_eq!(
        accepted_ips.iter().filter(|ip| **ip == public_ip).count(),
        public_limit,
        "ordinary inbound peers should only use the public slots"
    );
    assert_eq!(
        accepted_ips
            .iter()
            .filter(|ip| **ip == zcashd_compat_ip)
            .count(),
        1,
        "the canonically matched zcashd-compat peer should use the reserved slot"
    );

    std::mem::drop(connections);
}

/// Test the listener does not add zcashd-compat peers to the recent-IP throttle.
#[tokio::test]
async fn listener_zcashd_compat_reconnect_bypasses_recent_ip_limit() {
    let _init_guard = zebra_test::init();

    // This test requires an IPv4 network stack with 127.0.0.1 as localhost.
    let zcashd_compat_ip = Ipv4Addr::new(127, 0, 0, 2);
    let success_disconnect_inbound_handshaker =
        service_fn(|req: HandshakeRequest<TcpStream>| async move {
            let HandshakeRequest {
                data_stream: tcp_stream,
                connected_addr,
                connection_tracker,
            } = req;

            let (fake_client, _harness) = ClientTestHarness::build()
                .with_connected_addr(connected_addr)
                .finish();

            std::mem::drop(connection_tracker);
            std::mem::drop(tcp_stream);
            tokio::task::yield_now().await;

            Ok(fake_client)
        });

    let mut config = Config {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        peerset_initial_target_size: 1,
        max_connections_per_ip: 1,
        ..Config::default()
    };
    let (tcp_listener, listen_addr) = open_listener(&config.clone()).await;
    config.listen_addr = listen_addr;

    let (peerset_tx, mut peerset_rx) = mpsc::channel::<DiscoveredPeer>(2);
    let (_bans_tx, bans_rx) = tokio::sync::watch::channel(Default::default());

    let listen_fut = accept_inbound_connections(
        config,
        tcp_listener,
        MIN_INBOUND_PEER_CONNECTION_INTERVAL_FOR_TESTS,
        success_disconnect_inbound_handshaker,
        peerset_tx,
        bans_rx,
        vec![zcashd_compat_ip.into()],
    );
    let listen_task_handle = tokio::spawn(listen_fut);

    let first_connection = connect_from(zcashd_compat_ip, listen_addr).await;
    tokio::time::sleep(MIN_INBOUND_PEER_CONNECTION_INTERVAL_FOR_TESTS * 2).await;
    let second_connection = connect_from(zcashd_compat_ip, listen_addr).await;

    tokio::time::sleep(ZCASHD_COMPAT_LISTENER_TEST_DURATION).await;

    listen_task_handle.abort();
    tokio::task::yield_now().await;
    assert_listener_task_cancelled(listen_task_handle);

    assert_eq!(
        drain_discovered_peers(&mut peerset_rx),
        2,
        "rapid zcashd-compat reconnects should bypass the recent-IP throttle"
    );

    std::mem::drop(first_connection);
    std::mem::drop(second_connection);
}

/// Test bans are applied before the zcashd-compat reserved slot.
#[tokio::test]
async fn listener_bans_zcashd_compat_peer_before_reserved_slot() {
    let _init_guard = zebra_test::init();

    // This test requires an IPv4 network stack with 127.0.0.1 as localhost.
    let zcashd_compat_ip = Ipv4Addr::new(127, 0, 0, 2);
    let unreachable_inbound_handshaker = service_fn(|_| async {
        unreachable!("banned zcashd-compat peer should never reach the handshaker")
    });

    let mut config = Config {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        peerset_initial_target_size: 1,
        ..Config::default()
    };
    let (tcp_listener, listen_addr) = open_listener(&config.clone()).await;
    config.listen_addr = listen_addr;

    let (peerset_tx, mut peerset_rx) = mpsc::channel::<DiscoveredPeer>(1);
    let mut bans = crate::BanList::default();
    bans.ban(zcashd_compat_ip.into());
    let (bans_tx, bans_rx) = tokio::sync::watch::channel(bans);

    let listen_fut = accept_inbound_connections(
        config,
        tcp_listener,
        MIN_INBOUND_PEER_CONNECTION_INTERVAL_FOR_TESTS,
        unreachable_inbound_handshaker,
        peerset_tx,
        bans_rx,
        vec![zcashd_compat_ip.into()],
    );
    let listen_task_handle = tokio::spawn(listen_fut);

    let banned_connection = connect_from(zcashd_compat_ip, listen_addr).await;

    tokio::time::sleep(ZCASHD_COMPAT_LISTENER_TEST_DURATION).await;

    listen_task_handle.abort();
    tokio::task::yield_now().await;
    assert_listener_task_cancelled(listen_task_handle);

    assert_eq!(
        drain_discovered_peers(&mut peerset_rx),
        0,
        "banned zcashd-compat peers must not be admitted"
    );

    std::mem::drop(bans_tx);
    std::mem::drop(banned_connection);
}

/// Test that inbound connections accepted on a dual-stack listener are canonicalized,
/// so that IPv4 peers arriving as IPv4-mapped IPv6 addresses are keyed the same way as
/// the ban set, the recent-IP limiter, and the peer set.
#[tokio::test]
async fn listener_canonicalizes_ipv4_mapped_inbound_addrs() {
    let _init_guard = zebra_test::init();

    // This test requires an IPv4 network stack with 127.0.0.1 as localhost.
    // And a dual-stack IPv6 listener.
    if zebra_test::net::zebra_skip_ipv6_tests() {
        return;
    }

    let peer_ip = Ipv4Addr::LOCALHOST;
    let (peer_tracker_tx, mut peer_tracker_rx) = mpsc::unbounded();

    let success_stay_open_inbound_handshaker =
        service_fn(move |req: HandshakeRequest<TcpStream>| {
            let peer_tracker_tx = peer_tracker_tx.clone();
            async move {
                let HandshakeRequest {
                    data_stream: tcp_stream,
                    connected_addr,
                    connection_tracker,
                } = req;

                let ConnectedAddr::InboundDirect { addr } = connected_addr else {
                    unreachable!("inbound listener handshakes use inbound direct addresses");
                };

                let (fake_client, _harness) = ClientTestHarness::build()
                    .with_connected_addr(connected_addr)
                    .finish();

                peer_tracker_tx
                    .unbounded_send((addr.ip(), tcp_stream, connection_tracker))
                    .expect("unexpected error sending to unbounded channel");

                Ok(fake_client)
            }
        });

    let mut config = Config {
        listen_addr: "[::]:0".parse().unwrap(),
        peerset_initial_target_size: 1,
        max_connections_per_ip: usize::MAX,
        ..Config::default()
    };
    let (tcp_listener, listen_addr) = open_listener(&config.clone()).await;
    config.listen_addr = listen_addr;

    let (peerset_tx, mut peerset_rx) = mpsc::channel::<DiscoveredPeer>(2);
    let (_bans_tx, bans_rx) = tokio::sync::watch::channel(Default::default());

    let listen_fut = accept_inbound_connections(
        config,
        tcp_listener,
        MIN_INBOUND_PEER_CONNECTION_INTERVAL_FOR_TESTS,
        success_stay_open_inbound_handshaker,
        peerset_tx,
        bans_rx,
        Vec::new(),
    );
    let listen_task_handle = tokio::spawn(listen_fut);

    // Connect over IPv4 to the dual-stack listener, so the accepted address is
    // the IPv4-mapped IPv6 form `::ffff:127.0.0.1`.
    let ipv4_listen_addr = SocketAddr::new(peer_ip.into(), listen_addr.port());
    let connection = connect_from(peer_ip, ipv4_listen_addr).await;

    tokio::time::sleep(ZCASHD_COMPAT_LISTENER_TEST_DURATION).await;

    listen_task_handle.abort();
    tokio::task::yield_now().await;
    assert_listener_task_cancelled(listen_task_handle);

    let mut accepted_ips = Vec::new();
    while let Ok((ip, peer_connection, peer_tracker)) = peer_tracker_rx.try_recv() {
        accepted_ips.push(ip);
        std::mem::drop(peer_connection);
        std::mem::drop(peer_tracker);
    }

    let mut peer_set_ips = Vec::new();
    while let Ok((addr, _client)) = peerset_rx.try_recv() {
        peer_set_ips.push(addr.ip());
    }

    assert_eq!(
        accepted_ips,
        vec![IpAddr::V4(peer_ip)],
        "inbound addresses must be canonicalized before they are used as keys"
    );
    assert_eq!(
        peer_set_ips,
        vec![IpAddr::V4(peer_ip)],
        "peer set keys must be canonical, so that ban and per-IP checks match"
    );

    std::mem::drop(connection);
}

/// Test that a ban on an IPv4 address is enforced against an inbound connection that
/// presents the IPv4-mapped IPv6 form of that address on a dual-stack listener.
#[tokio::test]
async fn listener_bans_ipv4_mapped_inbound_connection() {
    let _init_guard = zebra_test::init();

    // This test requires an IPv4 network stack with 127.0.0.1 as localhost.
    // And a dual-stack IPv6 listener.
    if zebra_test::net::zebra_skip_ipv6_tests() {
        return;
    }

    let banned_ip = Ipv4Addr::LOCALHOST;
    let unreachable_inbound_handshaker = service_fn(|_| async {
        unreachable!("banned inbound peers should never reach the handshaker")
    });

    let mut config = Config {
        listen_addr: "[::]:0".parse().unwrap(),
        peerset_initial_target_size: 1,
        ..Config::default()
    };
    let (tcp_listener, listen_addr) = open_listener(&config.clone()).await;
    config.listen_addr = listen_addr;

    let (peerset_tx, mut peerset_rx) = mpsc::channel::<DiscoveredPeer>(1);
    // The ban is stored in the canonical IPv4 form, like `MetaAddr::new_misbehavior`
    // stores it.
    let mut bans = crate::BanList::default();
    bans.ban(banned_ip.into());
    let (bans_tx, bans_rx) = tokio::sync::watch::channel(bans);

    let listen_fut = accept_inbound_connections(
        config,
        tcp_listener,
        MIN_INBOUND_PEER_CONNECTION_INTERVAL_FOR_TESTS,
        unreachable_inbound_handshaker,
        peerset_tx,
        bans_rx,
        Vec::new(),
    );
    let listen_task_handle = tokio::spawn(listen_fut);

    // The banned peer connects over IPv4, so the listener accepts it as `::ffff:127.0.0.1`.
    let ipv4_listen_addr = SocketAddr::new(banned_ip.into(), listen_addr.port());
    let banned_connection = connect_from(banned_ip, ipv4_listen_addr).await;

    tokio::time::sleep(ZCASHD_COMPAT_LISTENER_TEST_DURATION).await;

    listen_task_handle.abort();
    tokio::task::yield_now().await;
    assert_listener_task_cancelled(listen_task_handle);

    assert_eq!(
        drain_discovered_peers(&mut peerset_rx),
        0,
        "banned IPv4 peers must not be admitted as IPv4-mapped IPv6 peers"
    );

    std::mem::drop(bans_tx);
    std::mem::drop(banned_connection);
}

/// End-to-end test: a peer that is banned while it is connected must be dropped from the
/// peer set, including when it connected to a dual-stack listener as IPv4-mapped IPv6.
///
/// Uses the real listener, a real TCP connection, a real handshake, and the real
/// misbehaviour channel returned by [`init()`].
#[tokio::test]
async fn banned_connected_inbound_peer_is_dropped_from_peer_set() {
    let _init_guard = zebra_test::init();

    // This test requires an IPv4 network stack with 127.0.0.1 as localhost.
    // And a dual-stack IPv6 listener.
    if zebra_test::net::zebra_skip_ipv6_tests() {
        return;
    }

    let peers_inbound_service =
        service_fn(|_req| async move { Ok::<Response, BoxError>(Response::Peers(Vec::new())) });

    let config = Config {
        listen_addr: "[::]:0".parse().unwrap(),
        peerset_initial_target_size: 1,

        // Stop Zebra making outbound connections
        initial_mainnet_peers: IndexSet::new(),
        initial_testnet_peers: IndexSet::new(),
        cache_dir: CacheDir::disabled(),

        ..Config::default()
    };

    let (mut peer_set, address_book, misbehavior_tx, _advertiser) = init(
        config,
        peers_inbound_service,
        NoChainTip,
        "Test user agent".to_string(),
    )
    .await;

    let listen_addr = address_book.lock().unwrap().local_listener_socket_addr();
    let peer_ip = Ipv4Addr::LOCALHOST;

    // Connect over IPv4, so the listener accepts `::ffff:127.0.0.1`.
    let ipv4_listen_addr = SocketAddr::new(peer_ip.into(), listen_addr.port());
    let _connected_peer = connect_isolated_tcp_direct_with_inbound(
        &Mainnet,
        ipv4_listen_addr,
        "Test peer user agent".to_string(),
        peers_inbound_service,
    )
    .await
    .expect("local listener connection succeeds");

    // The peer set routes requests to the connected peer before it is banned.
    //
    // `peer_set` is a `Buffer`, so its `poll_ready` only checks the buffer's capacity: the
    // only way to tell whether the peer set has a usable peer is to send it a request.
    let response = tokio::time::timeout(
        PEER_SET_BAN_TEST_TIMEOUT,
        peer_set
            .ready()
            .await
            .expect("peer set buffer is ready")
            .call(Request::Peers),
    )
    .await;

    assert!(
        response.is_ok(),
        "the connected peer should answer requests before it is banned"
    );

    // Ban the peer, using the same channel that block and transaction verification uses.
    misbehavior_tx
        .send(MisbehaviorReport::new(
            PeerSocketAddr::from(SocketAddr::new(peer_ip.into(), ipv4_listen_addr.port())),
            constants::MAX_PEER_MISBEHAVIOR_SCORE,
            "test misbehavior",
        ))
        .await
        .expect("misbehavior channel is open");

    // # Correctness
    //
    // Misbehaviour updates are batched behind a flush timer, so the ban does not exist yet.
    // Wait for it to actually appear in the address book before checking the peer set,
    // otherwise this test passes whenever the timer hasn't fired, whatever the peer set does.
    let ban_deadline = Instant::now() + MISBEHAVIOR_FLUSH_TIMEOUT;
    let banned_ip: IpAddr = peer_ip.into();
    loop {
        if address_book.lock().unwrap().bans().is_banned(banned_ip) {
            break;
        }

        assert!(
            Instant::now() < ban_deadline,
            "the misbehaviour update should be flushed and banned within {MISBEHAVIOR_FLUSH_TIMEOUT:?}"
        );

        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // The banned peer must be dropped, so there is no peer left to route a request to.
    //
    // # Correctness
    //
    // Poll until the peer set stops answering, rather than waiting out a single long timeout.
    // This keeps the test fast when the peer is dropped promptly, but still gives a loaded
    // runner the full `PEER_SET_BAN_TEST_TIMEOUT` before the test fails.
    //
    // A single unanswered poll isn't enough: on a loaded runner it can just be scheduling
    // jitter, and treating that as success would make this test pass while the peer is still
    // connected. So the peer set has to miss `PEER_SET_UNREADY_POLLS` polls in a row.
    //
    // These polls must stay few: each request that is abandoned at the timeout keeps its
    // `Buffer` permit until the worker handles it, and the worker is blocked precisely because
    // there is no peer. `PEERSET_BUFFER_SIZE` is 3, so `peer_set.ready()` - which is outside
    // the timeout - would block forever if we ever abandoned that many requests.
    let drop_deadline = Instant::now() + PEER_SET_BAN_TEST_TIMEOUT;
    let mut unanswered_polls = 0;
    let mut abandoned_requests = 0;
    while unanswered_polls < PEER_SET_UNREADY_POLLS {
        let response = tokio::time::timeout(
            PEER_SET_UNREADY_POLL_TIMEOUT,
            peer_set
                .ready()
                .await
                .expect("peer set buffer is ready")
                .call(Request::Peers),
        )
        .await;

        if response.is_err() {
            unanswered_polls += 1;
            abandoned_requests += 1;

            // Fail rather than hang if the buffer is about to fill up, because
            // `peer_set.ready()` is outside the timeout above.
            assert!(
                abandoned_requests < constants::PEERSET_BUFFER_SIZE,
                "a banned peer must be dropped from the peer set, so its requests can't be routed"
            );

            continue;
        }

        unanswered_polls = 0;

        assert!(
            Instant::now() < drop_deadline,
            "a banned peer must be dropped from the peer set, so its requests can't be routed"
        );

        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Test the listener with the default inbound peer limit, and a handshaker that always errors.
#[tokio::test]
async fn listener_peer_limit_default_handshake_error() {
    let _init_guard = zebra_test::init();

    // This test requires an IPv4 network stack with 127.0.0.1 as localhost.
    let error_inbound_handshaker =
        service_fn(|_| async { Err("test inbound handshaker always returns errors".into()) });

    let (_config, mut peerset_rx) =
        spawn_inbound_listener_with_peer_limit(None, None, error_inbound_handshaker).await;

    let peer_result = peerset_rx.try_recv();
    assert!(
        // `Err(TryRecvError::Empty)` means no peers are available and the channel is still open.
        // `Err(TryRecvError::Closed)` means the channel is closed.
        peer_result.is_err(),
        "unexpected peer when all handshakes error: {peer_result:?}",
    );
}

/// Test the listener with the default inbound peer limit,
/// and a handshaker that returns success then disconnects the peer.
#[tokio::test]
async fn listener_peer_limit_default_handshake_ok_then_drop() {
    let _init_guard = zebra_test::init();

    // This test requires an IPv4 network stack with 127.0.0.1 as localhost.
    let success_disconnect_inbound_handshaker =
        service_fn(|req: HandshakeRequest<TcpStream>| async move {
            let HandshakeRequest {
                data_stream: tcp_stream,
                connected_addr: _,
                connection_tracker,
            } = req;

            let (fake_client, _harness) = ClientTestHarness::build().finish();

            // Actually close the connection.
            std::mem::drop(connection_tracker);
            std::mem::drop(tcp_stream);

            Ok(fake_client)
        });

    let (config, mut peerset_rx) = spawn_inbound_listener_with_peer_limit(
        None,
        usize::MAX,
        success_disconnect_inbound_handshaker,
    )
    .await;

    let mut peer_count: usize = 0;
    loop {
        let peer_result = peerset_rx.try_recv();
        match peer_result {
            // A peer handshake succeeded.
            Ok(_peer_change) => peer_count += 1,
            // The channel is closed or there are no messages left in the channel.
            Err(_) => break,
        }
    }

    assert!(
        peer_count > config.peerset_inbound_connection_limit(),
        "unexpected number of peer connections {}, should be over the limit of {}",
        peer_count,
        config.peerset_inbound_connection_limit(),
    );
}

/// Test the listener with the default inbound peer limit,
/// and a handshaker that returns success then holds the peer open.
#[tokio::test]
async fn listener_peer_limit_default_handshake_ok_stay_open() {
    let _init_guard = zebra_test::init();

    // This test requires an IPv4 network stack with 127.0.0.1 as localhost.
    let (peer_tracker_tx, mut peer_tracker_rx) = mpsc::unbounded();

    let success_stay_open_inbound_handshaker =
        service_fn(move |req: HandshakeRequest<TcpStream>| {
            let peer_tracker_tx = peer_tracker_tx.clone();
            async move {
                let HandshakeRequest {
                    data_stream: mut tcp_stream,
                    connected_addr: _,
                    connection_tracker,
                } = req;

                let (fake_client, _harness) = ClientTestHarness::build().finish();

                // Signal acceptance without closing the connection.
                tcp_stream.write_all(&[0]).await.expect("test peer is open");

                // Make the connection staying open.
                peer_tracker_tx
                    .unbounded_send((tcp_stream, connection_tracker))
                    .expect("unexpected error sending to unbounded channel");

                Ok(fake_client)
            }
        });

    let (config, mut peerset_rx) =
        spawn_inbound_listener_with_peer_limit(None, None, success_stay_open_inbound_handshaker)
            .await;

    let mut peer_change_count: usize = 0;
    loop {
        let peer_change_result = peerset_rx.try_recv();
        match peer_change_result {
            // A peer handshake succeeded.
            Ok(_peer_change) => peer_change_count += 1,
            // The channel is closed or there are no messages left in the channel.
            Err(_) => break,
        }
    }

    let mut peer_tracker_count: usize = 0;
    loop {
        let peer_tracker_result = peer_tracker_rx.try_recv();
        match peer_tracker_result {
            // We held this peer connection and tracker open until now.
            Ok((peer_connection, peer_tracker)) => {
                std::mem::drop(peer_connection);
                std::mem::drop(peer_tracker);
                peer_tracker_count += 1;
            }

            // The channel is closed or there are no messages left in the channel.
            Err(_) => break,
        }
    }

    assert!(
        peer_change_count <= config.peerset_inbound_connection_limit(),
        "unexpected number of peer changes {}, over limit of {}, had {} peer trackers",
        peer_change_count,
        config.peerset_inbound_connection_limit(),
        peer_tracker_count,
    );

    assert!(
        peer_tracker_count <= config.peerset_inbound_connection_limit(),
        "unexpected number of peer trackers {}, over limit of {}, had {} peer changes",
        peer_tracker_count,
        config.peerset_inbound_connection_limit(),
        peer_change_count,
    );
}

/// Test that Zebra sets `TCP_NODELAY` on the TCP sockets of inbound and outbound peer connections.
#[tokio::test]
async fn peer_tcp_connections_disable_nagle() {
    let _init_guard = zebra_test::init();

    // This test requires an IPv4 network stack with 127.0.0.1 as localhost.
    let (inbound_nodelay_tx, mut inbound_nodelay_rx) = mpsc::unbounded();

    // The listener has already called `set_tcp_nodelay()` on the stream when it calls the
    // handshaker, so this reads the option the real inbound handshake would see.
    let nodelay_inbound_handshaker = service_fn(move |req: HandshakeRequest<TcpStream>| {
        let inbound_nodelay_tx = inbound_nodelay_tx.clone();
        async move {
            inbound_nodelay_tx
                .unbounded_send(req.data_stream.nodelay())
                .expect("unexpected error sending to unbounded channel");

            let (fake_client, _harness) = ClientTestHarness::build().finish();

            Ok(fake_client)
        }
    });

    let config = Config {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        ..Config::default()
    };
    let (tcp_listener, listen_addr) = open_listener(&config.clone()).await;

    let (peerset_tx, _peerset_rx) = mpsc::channel::<DiscoveredPeer>(1);
    let (_bans_tx, bans_rx) = tokio::sync::watch::channel(Default::default());

    let listen_fut = accept_inbound_connections(
        config,
        tcp_listener,
        MIN_INBOUND_PEER_CONNECTION_INTERVAL_FOR_TESTS,
        nodelay_inbound_handshaker,
        peerset_tx,
        bans_rx,
        Vec::new(),
    );
    let listen_task_handle = tokio::spawn(listen_fut);

    // Outbound side: the socket from the connect helper that the outbound connector uses.
    let outbound_stream = peer::connect_tcp_nodelay(listen_addr)
        .await
        .expect("connecting to a local listener should succeed");
    assert!(
        outbound_stream
            .nodelay()
            .expect("reading TCP_NODELAY on an open socket should succeed"),
        "outbound peer connections should disable Nagle's algorithm",
    );

    // Inbound side: the result from the fake handshaker, for the same connection.
    let inbound_nodelay = tokio::time::timeout(LISTENER_TEST_TIMEOUT, inbound_nodelay_rx.next())
        .await
        .expect("the listener should hand the inbound connection to the handshaker")
        .expect("the handshaker keeps its sender until it is dropped with the listener");
    assert!(
        inbound_nodelay.expect("reading TCP_NODELAY on an open socket should succeed"),
        "inbound peer connections should disable Nagle's algorithm",
    );

    listen_task_handle.abort();
    tokio::task::yield_now().await;
    assert_listener_task_cancelled(listen_task_handle);

    std::mem::drop(outbound_stream);
}

/// Test if the initial seed peer connections is rate-limited.
#[tokio::test]
async fn add_initial_peers_is_rate_limited() {
    let _init_guard = zebra_test::init();

    // This test should not require network access.

    // We don't need to actually connect to the peers; we only need to check
    // if the connection attempts is rate-limited. Therefore, just return an error.
    let outbound_connector =
        service_fn(|_| async { Err("test outbound connector always returns errors".into()) });

    const PEER_COUNT: usize = 10;

    let before = Instant::now();

    let (initial_peers_task_handle, peerset_rx, address_book_updater_task_handle) =
        spawn_add_initial_peers(PEER_COUNT, outbound_connector).await;
    let connections = peerset_rx.take(PEER_COUNT).collect::<Vec<_>>().await;

    let elapsed = Instant::now() - before;

    // Errors are ignored, so we don't expect any peers here
    assert_eq!(connections.len(), 0);
    // Make sure the rate limiting worked by checking if it took long enough
    assert!(
        elapsed
            > constants::MIN_OUTBOUND_PEER_CONNECTION_INTERVAL
                .saturating_mul((PEER_COUNT - 1) as u32),
        "elapsed only {elapsed:?}"
    );

    let initial_peers_result = initial_peers_task_handle.await;
    assert!(
        matches!(initial_peers_result, Ok(Ok(_))),
        "unexpected error or panic in add_initial_peers task: {initial_peers_result:?}",
    );

    // Check for panics or errors in the address book updater task.
    let updater_result = address_book_updater_task_handle.now_or_never();
    assert!(
        updater_result.is_none()
            || matches!(updater_result, Some(Err(ref join_error)) if join_error.is_cancelled())
            // The task method only returns one kind of error.
            // We can't check for error equality due to type erasure,
            // and we can't downcast due to ownership.
            || matches!(updater_result, Some(Ok(Err(ref _all_senders_closed)))),
        "unexpected error or panic in address book updater task: {updater_result:?}",
    );
}

/// Startup must suppress nonce-reuse targets from both configuration and the disk cache.
#[tokio::test]
async fn initial_peer_nonce_reuse_is_suppressed() {
    let _init_guard = zebra_test::init();
    check_initial_peer_failure(true).await;
}

/// Other startup failures must leave their targets available for the crawler to retry.
#[tokio::test]
async fn initial_peer_other_errors_remain_retryable() {
    let _init_guard = zebra_test::init();
    check_initial_peer_failure(false).await;
}

async fn check_initial_peer_failure(nonce_reuse: bool) {
    let addr: PeerSocketAddr = "127.1.1.1:8233".parse().unwrap();
    for from_cache in [false, true] {
        let cache = tempfile::tempdir().unwrap();
        let mut config = Config {
            initial_mainnet_peers: IndexSet::new(),
            initial_testnet_peers: IndexSet::new(),
            cache_dir: CacheDir::disabled(),
            listen_addr: "0.0.0.0:0".parse().unwrap(),
            network: Mainnet,
            peerset_initial_target_size: 1,
            ..Config::default()
        };
        if from_cache {
            config.cache_dir = CacheDir::custom_path(cache.path());
            config.update_peer_cache([addr].into()).await.unwrap();
        } else {
            config
                .initial_mainnet_peers
                .insert(addr.remove_socket_addr_privacy().to_string());
        }

        let (
            address_book,
            _bans_receiver,
            _address_book_updater,
            address_book_service,
            _address_metrics,
            updater_task,
        ) = AddressBookUpdater::spawn(&config, config.listen_addr);
        let connector_book = address_book.clone();
        let outbound_connector = service_fn(move |req: OutboundConnectorRequest| {
            assert_eq!(req.addr, addr);
            assert!(connector_book.lock().unwrap().get(addr).is_some());
            async move {
                let error: BoxError = if nonce_reuse {
                    peer::HandshakeError::RemoteNonceReuse.into()
                } else {
                    std::io::Error::from(std::io::ErrorKind::ConnectionRefused).into()
                };
                Err(error)
            }
        });
        let (peerset_tx, mut peerset_rx) = mpsc::channel::<DiscoveredPeer>(1);
        tokio::time::timeout(
            LISTENER_TEST_TIMEOUT,
            add_initial_peers(config, outbound_connector, peerset_tx, address_book_service),
        )
        .await
        .expect("the initial handshake should finish")
        .expect("a failed handshake should not fail startup");
        assert!(matches!(peerset_rx.next().now_or_never(), Some(None)));

        {
            let mut book = address_book.lock().unwrap();
            assert_eq!(
                book.get(addr).is_none(),
                nonce_reuse,
                "from_cache={from_cache}"
            );
            if !nonce_reuse {
                assert_eq!(
                    book.get(addr).unwrap().last_connection_state,
                    PeerAddrState::NeverAttemptedGossiped,
                );
            }
            assert_eq!(
                book.update(MetaAddr::new_initial_peer(addr)).is_none(),
                nonce_reuse,
                "suppressed initial peers must not be restored by seed recovery"
            );
        }
        updater_task.abort();
    }
}

/// Test that self-connections fail.
//
// TODO:
// - add a unit test that makes sure the error is a nonce reuse error
// - add a unit test that makes sure connections that replay nonces also get rejected
#[tokio::test]
async fn self_connections_should_fail() {
    let _init_guard = zebra_test::init();

    // This test requires an IPv4 network stack with 127.0.0.1 as localhost.
    const TEST_PEERSET_INITIAL_TARGET_SIZE: usize = 3;
    const TEST_CRAWL_NEW_PEER_INTERVAL: Duration = Duration::from_secs(1);

    // If we get an inbound request from a peer, the test has a bug,
    // because self-connections should fail at the handshake stage.
    let unreachable_inbound_service =
        service_fn(|_| async { unreachable!("inbound service should never be called") });

    let force_listen_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();

    let no_initial_peers_config = Config {
        crawl_new_peer_interval: TEST_CRAWL_NEW_PEER_INTERVAL,

        initial_mainnet_peers: IndexSet::new(),
        initial_testnet_peers: IndexSet::new(),
        cache_dir: CacheDir::disabled(),

        ..Config::default()
    };

    let (_network, address_book) = init_with_peer_limit(
        TEST_PEERSET_INITIAL_TARGET_SIZE,
        unreachable_inbound_service,
        Mainnet,
        force_listen_addr,
        no_initial_peers_config,
    )
    .await;

    // Insert our own address into the address book, and make sure it works
    let (real_self_listener, updated_addr) = {
        let mut unlocked_address_book = address_book
            .lock()
            .expect("unexpected panic in address book");

        let real_self_listener = unlocked_address_book.local_listener_meta_addr(Utc::now());

        // Set a fake listener to get past the check for adding our own address
        unlocked_address_book.set_local_listener("192.168.0.0:1".parse().unwrap());

        let updated_addr = unlocked_address_book.update(
            real_self_listener
                .clone()
                .new_gossiped_change()
                .expect("change is valid"),
        );

        std::mem::drop(unlocked_address_book);

        (real_self_listener, updated_addr)
    };

    // Make sure we modified the address book correctly
    let updated_addr =
        updated_addr.expect("inserting our own address into the address book failed");
    assert_eq!(
        updated_addr.addr(),
        real_self_listener.addr(),
        "wrong address inserted into address book"
    );
    assert_ne!(
        updated_addr.addr().ip(),
        Ipv4Addr::UNSPECIFIED,
        "invalid address inserted into address book: ip must be valid for inbound connections"
    );
    assert_ne!(
        updated_addr.addr().port(),
        0,
        "invalid address inserted into address book: port must be valid for inbound connections"
    );

    // Wait for the crawler's nonce-reuse failure to remove the dial target.
    tokio::time::timeout(CRAWLER_TEST_DURATION, async {
        loop {
            if address_book
                .lock()
                .expect("unexpected panic in address book")
                .get(real_self_listener.addr())
                .is_none()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the crawler should suppress the self address");
}

/// Test that the number of nonces is limited when peers send an invalid response or
/// if handshakes time out and are dropped.
#[tokio::test]
async fn remnant_nonces_from_outbound_connections_are_limited() {
    use tower::timeout::TimeoutLayer;

    let _init_guard = zebra_test::init();

    // This test requires an IPv4 network stack with 127.0.0.1 as localhost.
    const TEST_PEERSET_INITIAL_TARGET_SIZE: usize = 3;

    // Create a test config that listens on an unused port.
    let listen_addr = "127.0.0.1:0".parse().unwrap();
    let config = Config {
        listen_addr,
        peerset_initial_target_size: TEST_PEERSET_INITIAL_TARGET_SIZE,
        ..Config::default()
    };

    let hs_timeout = TimeoutLayer::new(constants::HANDSHAKE_TIMEOUT);
    let nil_inbound_service =
        tower::service_fn(|_req| async move { Ok::<Response, BoxError>(Response::Nil) });

    let hs = peer::Handshake::builder()
        .with_config(config.clone())
        .with_inbound_service(nil_inbound_service)
        .with_user_agent(("Test user agent").to_string())
        .with_latest_chain_tip(NoChainTip)
        .want_transactions(true)
        .finish()
        .expect("configured all required parameters");

    let mut outbound_connector = hs_timeout.layer(peer::Connector::new(hs.clone()));

    let mut active_outbound_connections = ActiveConnectionCounter::new_counter();

    let expected_max_nonces = config.peerset_total_connection_limit();
    let num_connection_attempts = 2 * expected_max_nonces;

    for i in 1..num_connection_attempts {
        let expected_nonce_count = expected_max_nonces.min(i);

        let (tcp_listener, addr) = open_listener(&config.clone()).await;

        tokio::spawn(async move {
            let (mut tcp_stream, _addr) = tcp_listener
                .accept()
                .await
                .expect("client connection should succeed");

            tcp_stream
                .shutdown()
                .await
                .expect("shutdown should succeed");
        });

        let outbound_connector = outbound_connector
            .ready()
            .await
            .expect("outbound connector never errors");

        let connection_tracker = active_outbound_connections.track_connection();

        let req = OutboundConnectorRequest {
            addr: addr.into(),
            connection_tracker,
        };

        outbound_connector
            .call(req)
            .await
            .expect_err("connection attempt should fail");

        let nonce_count = hs.nonce_count().await;

        assert!(
            expected_max_nonces >= nonce_count,
            "number of nonces should be limited to `peerset_total_connection_limit`"
        );

        assert!(
            expected_nonce_count == nonce_count,
            "number of nonces should be the lesser of the number of closed connections and `peerset_total_connection_limit`"
        )
    }
}

/// Test that [`init`] does not deadlock in `add_initial_peers`,
/// even if the seeders return a lot of peers.
#[tokio::test]
async fn add_initial_peers_deadlock() {
    // The `PEER_COUNT` is the amount of initial seed peers. The value is set so
    // that the peers fill up `PEERSET_INITIAL_TARGET_SIZE`, fill up the channel
    // for sending unused peers to the `AddressBook`, and so that there are
    // still some extra peers left.
    const PEER_COUNT: usize = 200;
    const PEERSET_INITIAL_TARGET_SIZE: usize = 2;
    const TIME_LIMIT: Duration = Duration::from_secs(20);

    let _init_guard = zebra_test::init();

    // This test requires an IPv4 network stack. Localhost should be enough.
    // Create a list of dummy IPs, and initialize a config using them as the
    // initial peers. The amount of these peers will overflow
    // `PEERSET_INITIAL_TARGET_SIZE`.
    let mut peers = IndexSet::new();
    for address_number in 0..PEER_COUNT {
        peers.insert(
            SocketAddr::new(Ipv4Addr::new(127, 1, 1, address_number as _).into(), 1).to_string(),
        );
    }

    // This test might fail on machines with no configured IPv4 addresses
    // (localhost should be enough).
    let unused_v4 = "0.0.0.0:0".parse().unwrap();

    let config = Config {
        initial_mainnet_peers: peers,
        peerset_initial_target_size: PEERSET_INITIAL_TARGET_SIZE,
        // Only use the configured dummy peers, not addresses from the default peer cache.
        cache_dir: CacheDir::disabled(),

        network: Network::Mainnet,
        listen_addr: unused_v4,

        ..Config::default()
    };

    let nil_inbound_service = service_fn(|_| async { Ok(Response::Nil) });

    let init_future = init(
        config,
        nil_inbound_service,
        NoChainTip,
        "Test user agent".to_string(),
    );

    tokio::time::timeout(TIME_LIMIT, init_future)
        .await
        .expect("should not timeout");
}

#[tokio::test]
async fn crawler_does_not_advertise_block_services_or_request_transactions() {
    async fn handshake(network: &Network, addr: SocketAddr) -> (PeerServices, bool) {
        let client = tokio::time::timeout(
            LISTENER_TEST_TIMEOUT,
            crate::connect_isolated_tcp_direct(network, addr, String::new()),
        )
        .await
        .unwrap()
        .unwrap();
        let version = &client.connection_info.remote;
        assert_eq!(version.address_from.untrusted_services(), version.services);
        (version.services, version.relay)
    }

    let _init_guard = zebra_test::init();

    for network in test_networks::public() {
        let config = Config {
            network: network.clone(),
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            initial_mainnet_peers: IndexSet::new(),
            initial_testnet_peers: IndexSet::new(),
            cache_dir: CacheDir::disabled(),
            compact_block_relay: true,
            ..Config::default()
        };
        let (_node, node_book, _sender, _) = init(
            config.clone(),
            service_fn(|_| async { Ok(Response::Nil) }),
            NoChainTip,
            "/node/".to_owned(),
        )
        .await;
        let node_addr = node_book.lock().unwrap().local_listener_socket_addr();
        assert_eq!(
            handshake(&network, node_addr).await,
            (
                PeerServices::NODE_NETWORK | PeerServices::NODE_COMPACT_BLOCKS,
                true
            )
        );

        let (book, crawler) = crate::init_crawler(config, NoChainTip, "/crawler/".to_owned()).await;
        let addr = book.lock().unwrap().local_listener_socket_addr();
        assert_eq!(
            handshake(&network, addr).await,
            (PeerServices::empty(), false)
        );
        {
            let book = book.lock().unwrap();
            assert_eq!(
                book.local_listener_meta_addr(Utc::now()).services(),
                Some(PeerServices::empty())
            );
            assert!(book
                .fresh_get_addr_response()
                .iter()
                .all(|peer| peer.addr() != addr.into()));
        }

        drop(crawler);
        tokio::time::timeout(LISTENER_TEST_TIMEOUT, async {
            while tokio::net::TcpStream::connect(addr).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dropping the guard closes the listener even while the address book is held");
    }
}

#[tokio::test]
async fn crawler_reports_every_getdata_item_missing_on_the_wire() {
    use crate::protocol::external::{Codec, InventoryHash, Message};
    use futures::SinkExt;
    use tokio_util::codec::Framed;
    use zebra_chain::{block, transaction};

    let _init_guard = zebra_test::init();
    tokio::time::timeout(LISTENER_TEST_TIMEOUT, async {
        let config = Config {
            network: Network::Mainnet,
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            initial_mainnet_peers: IndexSet::new(),
            cache_dir: CacheDir::disabled(),
            ..Config::default()
        };
        let codec = Codec::builder().for_network(&config.network).finish();
        let (book, _guard) = crate::init_crawler(config, NoChainTip, "/crawler/".to_owned()).await;
        let addr = book.lock().unwrap().local_listener_socket_addr();
        let mut peer = Framed::new(TcpStream::connect(addr).await.unwrap(), codec);
        let Some(Ok(Message::Version(mut version))) = peer.next().await else {
            panic!("expected the crawler's version");
        };
        version.nonce.0 ^= 1;
        version.services = PeerServices::NODE_NETWORK;
        peer.send(Message::Version(version)).await.unwrap();
        peer.send(Message::Verack).await.unwrap();
        assert_eq!(peer.next().await.unwrap().unwrap(), Message::Verack);
        peer.codec_mut().reconfigure_full_body_len();

        let blocks = (0..=constants::GETDATA_MAX_BLOCK_COUNT)
            .map(|i| InventoryHash::Block(block::Hash([u8::try_from(i).unwrap(); 32])))
            .collect();
        let mixed = vec![
            InventoryHash::Tx(transaction::Hash([1; 32])),
            InventoryHash::Block(block::Hash([2; 32])),
            InventoryHash::Wtx(transaction::WtxId {
                id: transaction::Hash([3; 32]),
                auth_digest: transaction::AuthDigest([4; 32]),
            }),
        ];
        let transactions = (0u32..50_000)
            .map(|i| {
                let mut hash = [0; 32];
                hash[..4].copy_from_slice(&i.to_le_bytes());
                InventoryHash::Tx(transaction::Hash(hash))
            })
            .collect();
        for items in [blocks, mixed, transactions] {
            peer.send(Message::GetData(items.clone())).await.unwrap();
            let Some(Ok(Message::NotFound(missing))) = peer.next().await else {
                panic!("expected notfound for {} items", items.len());
            };
            assert_eq!(missing.len(), items.len());
            assert!(missing == items);
        }
    })
    .await
    .expect("the crawler answers each request on the same connection");
}

#[tokio::test]
async fn crawler_answers_requests_and_keeps_the_connection_open() {
    use zebra_chain::{
        block,
        parameters::{testnet, Magic},
        transaction::{self, UnminedTxId},
    };

    let _init_guard = zebra_test::init();
    let custom = testnet::Parameters::build()
        .with_network_magic(Magic([0, 1, 0, 7]))
        .unwrap()
        .to_network()
        .unwrap();

    for network in test_networks::public().into_iter().chain([custom]) {
        let config = Config {
            network: network.clone(),
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            initial_mainnet_peers: IndexSet::new(),
            initial_testnet_peers: IndexSet::new(),
            cache_dir: CacheDir::disabled(),
            ..Config::default()
        };
        let (book, _guard) = crate::init_crawler(config, NoChainTip, "/crawler/".to_owned()).await;
        let addr = book.lock().unwrap().local_listener_socket_addr();
        let mut client = tokio::time::timeout(
            LISTENER_TEST_TIMEOUT,
            crate::connect_isolated_tcp_direct(&network, addr, String::new()),
        )
        .await
        .unwrap()
        .unwrap();

        let hash = block::Hash([1; 32]);
        let tx = UnminedTxId::Legacy(transaction::Hash([2; 32]));
        tokio::time::timeout(Duration::from_secs(5), async {
            for (request, response) in [
                (Request::Peers, Response::Peers(vec![])),
                (
                    Request::MempoolTransactionIds,
                    Response::TransactionIds(vec![]),
                ),
            ] {
                assert_eq!((&mut client).oneshot(request).await.unwrap(), response);
            }

            for request in [
                Request::BlocksByHash([hash].into()),
                Request::TransactionsById([tx].into()),
            ] {
                let error = (&mut client).oneshot(request).await.unwrap_err();
                assert!(error.inner_debug().contains("NotFoundResponse"), "{error}");
            }

            for request in [
                Request::FindBlocks {
                    known_blocks: vec![hash],
                    stop: None,
                },
                Request::FindHeaders {
                    known_blocks: vec![hash],
                    stop: None,
                },
            ] {
                let error = (&mut client).oneshot(request).await.unwrap_err();
                assert!(error.is_block_discovery_unsupported(), "{error}");
            }
            let pong = (&mut client)
                .oneshot(Request::Ping(crate::types::Nonce(42)))
                .await
                .unwrap();
            assert!(matches!(pong, Response::Pong(_)));
        })
        .await
        .expect("crawler replies must release the connection before the request timeout");
    }
}

/// Open a local listener on `listen_addr` for `network`.
/// Asserts that the local listener address works as expected.
async fn local_listener_port_with(listen_addr: SocketAddr, network: Network) {
    let config = Config {
        listen_addr,
        network,

        // Stop Zebra making outbound connections
        initial_mainnet_peers: IndexSet::new(),
        initial_testnet_peers: IndexSet::new(),
        cache_dir: CacheDir::disabled(),

        ..Config::default()
    };
    let inbound_service =
        service_fn(|_| async { unreachable!("inbound service should never be called") });

    let (_peer_service, address_book, _, _advertiser) = init(
        config,
        inbound_service,
        NoChainTip,
        "Test user agent".to_string(),
    )
    .await;
    let local_listener = address_book
        .lock()
        .unwrap()
        .local_listener_meta_addr(Utc::now());

    assert_ne!(
        local_listener.addr.port(),
        0,
        "dynamic ports are replaced with OS-assigned ports"
    );

    assert_eq!(
        local_listener.addr.ip(),
        listen_addr.ip(),
        "IP addresses are correctly propagated"
    );
}

/// Checks that the address book advertises the actual port while its listener is held open.
async fn local_listener_bound_port_with(listen_addr: SocketAddr, network: Network) {
    let config = Config {
        listen_addr,
        network,
        ..Config::default()
    };
    let (listener, bound_addr) = open_listener(&config).await;
    let (address_book, _, _, _, _, updater_task) = AddressBookUpdater::spawn(&config, bound_addr);
    let local_listener = address_book
        .lock()
        .unwrap()
        .local_listener_meta_addr(Utc::now());

    assert_eq!(
        local_listener.addr.port(),
        listener
            .local_addr()
            .expect("the listener has bound its address")
            .port(),
        "bound ports are correctly propagated"
    );
    assert_eq!(
        local_listener.addr.ip(),
        listen_addr.ip(),
        "IP addresses are correctly propagated"
    );
    updater_task.abort();
}

/// Initialize a peer set with `peerset_initial_target_size`, `inbound_service`, and `network`.
///
/// If `force_listen_addr` is set, binds the network listener to that address.
/// Otherwise, binds the network listener to an unused port on all network interfaces.
/// Uses `default_config` or Zebra's defaults for the rest of the configuration.
///
/// Returns the network owner and newly created [`AddressBook`] for testing.
async fn init_with_peer_limit<S>(
    peerset_initial_target_size: usize,
    inbound_service: S,
    network: Network,
    force_listen_addr: impl Into<Option<SocketAddr>>,
    default_config: impl Into<Option<Config>>,
) -> (crate::NetworkService, Arc<std::sync::Mutex<AddressBook>>)
where
    S: Service<Request, Response = Response, Error = BoxError> + Clone + Send + Sync + 'static,
    S::Future: Send + 'static,
{
    // This test might fail on machines with no configured IPv4 addresses
    // (localhost should be enough).
    let unused_v4 = "0.0.0.0:0".parse().unwrap();

    let default_config = default_config.into().unwrap_or_default();

    let config = Config {
        peerset_initial_target_size,

        network,
        listen_addr: force_listen_addr.into().unwrap_or(unused_v4),

        ..default_config
    };

    let (peer_service, address_book, _, _advertiser) = init(
        config,
        inbound_service,
        NoChainTip,
        "Test user agent".to_string(),
    )
    .await;

    (peer_service, address_book)
}

/// Run a peer crawler with `peerset_initial_target_size` and `outbound_connector`.
///
/// Uses the default values for all other config fields, except the initial peers and disk cache,
/// which are empty.
/// Does not bind a local listener.
///
/// Returns the generated [`Config`], and the peer set receiver.
async fn spawn_crawler_with_peer_limit<C>(
    peerset_initial_target_size: impl Into<Option<usize>>,
    outbound_connector: C,
) -> (Config, mpsc::Receiver<DiscoveredPeer>)
where
    C: Service<
            OutboundConnectorRequest,
            Response = (PeerSocketAddr, peer::Client),
            Error = BoxError,
        > + Clone
        + Send
        + 'static,
    C::Future: Send + 'static,
{
    // Create a test config.
    let mut config = Config {
        crawl_new_peer_interval: CRAWLER_TEST_CRAWL_NEW_PEER_INTERVAL,
        // Without initial peers or a disk cache, a crawler with no connections has no initial
        // peers to add again, which would add DNS seeder or cached peers to the address book.
        initial_mainnet_peers: IndexSet::new(),
        initial_testnet_peers: IndexSet::new(),
        cache_dir: CacheDir::disabled(),
        ..Config::default()
    };
    if let Some(peerset_initial_target_size) = peerset_initial_target_size.into() {
        config.peerset_initial_target_size = peerset_initial_target_size;
    }

    let (
        address_book,
        _bans_receiver,
        address_book_updater,
        address_book_service,
        _address_metrics,
        _address_book_updater_guard,
    ) = AddressBookUpdater::spawn(&config, config.listen_addr);

    // Add enough fake peers to go over the limit, even if the limit is zero.
    let over_limit_peers = config.peerset_outbound_connection_limit() * 2 + 1;
    let mut fake_peer = None;
    for address_number in 0..over_limit_peers {
        let addr = SocketAddr::new(Ipv4Addr::new(127, 1, 1, address_number as _).into(), 1);
        let addr = MetaAddr::new_gossiped_meta_addr(
            addr.into(),
            PeerServices::NODE_NETWORK,
            DateTime32::now(),
        );
        fake_peer = Some(addr.clone());
        let addr = addr
            .new_gossiped_change()
            .expect("created MetaAddr contains enough information to represent a gossiped address");

        address_book
            .lock()
            .expect("panic in previous thread while accessing the address book")
            .update(addr);
    }

    // Create a fake peer set.
    let fake_peer = fake_peer.expect("there is at least one fake peer");
    let nil_peer_set = service_fn(move |req| {
        let fake_peer = fake_peer.clone();
        async move {
            let rsp = match req {
                // Return the correct response variant for Peers requests,
                // reusing one of the peers we already provided.
                Request::Peers => Response::Peers(vec![fake_peer]),
                _ => unreachable!("unexpected request: {:?}", req),
            };

            Ok(rsp)
        }
    });

    // Make the channels large enough to hold all the peers.
    let (peerset_tx, peerset_rx) = mpsc::channel::<DiscoveredPeer>(over_limit_peers);
    let (mut demand_tx, demand_rx) = mpsc::channel::<MorePeers>(over_limit_peers);

    let (next_peer_service, crawl_service) =
        crawler_services(address_book_service.clone(), nil_peer_set);

    // Add fake demand over the limit.
    for _ in 0..over_limit_peers {
        let _ = demand_tx.try_send(MorePeers);
    }

    // Start the crawler.
    let crawl_fut = crawl_and_dial(
        config.clone(),
        demand_tx,
        demand_rx,
        next_peer_service,
        crawl_service,
        address_book_service,
        outbound_connector,
        peerset_tx,
        InitialConnections::empty(),
        address_book_updater,
    );
    let crawl_task_handle = tokio::spawn(crawl_fut);

    // Let the crawler run for a while.
    tokio::time::sleep(CRAWLER_TEST_DURATION).await;

    stop_crawler(crawl_task_handle).await;

    // Check the final address book contents.
    assert_eq!(
        address_book.lock().unwrap().peers().count(),
        over_limit_peers,
        "expected {} peers in Mainnet address book, but got: {:?}",
        over_limit_peers,
        address_book.lock().unwrap().address_metrics(Utc::now())
    );

    (config, peerset_rx)
}

/// Connects to `listen_addr` from a specific loopback `source_ip`.
async fn connect_from(source_ip: Ipv4Addr, listen_addr: SocketAddr) -> TcpStream {
    let socket = TcpSocket::new_v4().expect("test should create an IPv4 TCP socket");
    socket
        .bind(SocketAddr::new(source_ip.into(), 0))
        .expect("test should bind to a loopback source address");
    socket
        .connect(listen_addr)
        .await
        .expect("test should connect to the inbound listener")
}

/// Drains the accepted inbound peer tracker channel, returning the accepted peer IPs.
fn drain_accepted_inbound_ips(
    peer_tracker_rx: &mut mpsc::UnboundedReceiver<(IpAddr, TcpStream, ConnectionTracker)>,
) -> Vec<Ipv4Addr> {
    let mut accepted_ips = Vec::new();

    while let Ok((ip, peer_connection, peer_tracker)) = peer_tracker_rx.try_recv() {
        let IpAddr::V4(ip) = ip else {
            panic!("zcashd-compat listener tests only use IPv4 peers");
        };

        accepted_ips.push(ip);
        std::mem::drop(peer_connection);
        std::mem::drop(peer_tracker);
    }

    accepted_ips
}

/// Drains the discovered peer channel, returning the number of discovered peers.
fn drain_discovered_peers(peerset_rx: &mut mpsc::Receiver<DiscoveredPeer>) -> usize {
    let mut peer_count = 0;

    while peerset_rx.try_recv().is_ok() {
        peer_count += 1;
    }

    peer_count
}

/// Asserts that an aborted inbound listener task was cancelled without errors or panics.
fn assert_listener_task_cancelled(listen_task_handle: JoinHandle<Result<(), BoxError>>) {
    let listen_result = listen_task_handle.now_or_never();
    assert!(
        listen_result.is_none() || matches!(listen_result, Some(Err(ref e)) if e.is_cancelled()),
        "unexpected error or panic in inbound peer listener task: {listen_result:?}",
    );
}

/// Run an inbound peer listener with `peerset_initial_target_size` and `handshaker`.
///
/// Binds the local listener to an unused localhost port.
/// Uses the default values for all other config fields.
/// Fake handshakers that keep connections open must send one byte to signal completion.
///
/// Returns the generated [`Config`], and the peer set receiver.
async fn spawn_inbound_listener_with_peer_limit<S>(
    peerset_initial_target_size: impl Into<Option<usize>>,
    max_connections_per_ip: impl Into<Option<usize>>,
    listen_handshaker: S,
) -> (Config, mpsc::Receiver<DiscoveredPeer>)
where
    S: Service<peer::HandshakeRequest<TcpStream>, Response = peer::Client, Error = BoxError>
        + Clone
        + Send
        + Sync
        + 'static,
    S::Future: Send + 'static,
{
    // Create a test config that listens on an unused port.
    let listen_addr = "127.0.0.1:0".parse().unwrap();
    let mut config = Config {
        listen_addr,
        max_connections_per_ip: max_connections_per_ip
            .into()
            .unwrap_or(constants::DEFAULT_MAX_CONNS_PER_IP),
        ..Config::default()
    };

    if let Some(peerset_initial_target_size) = peerset_initial_target_size.into() {
        config.peerset_initial_target_size = peerset_initial_target_size;
    }

    // Open the listener port.
    let (tcp_listener, listen_addr) = open_listener(&config.clone()).await;

    // Make enough inbound connections to go over the limit, even if the limit is zero.
    // Make the channels large enough to hold all the connections.
    let over_limit_connections = config.peerset_inbound_connection_limit() * 2 + 1;
    let (peerset_tx, peerset_rx) = mpsc::channel::<DiscoveredPeer>(over_limit_connections);

    let (_bans_tx, bans_rx) = tokio::sync::watch::channel(Default::default());

    // Start listening for connections.
    let listen_fut = accept_inbound_connections(
        config.clone(),
        tcp_listener,
        MIN_INBOUND_PEER_CONNECTION_INTERVAL_FOR_TESTS,
        listen_handshaker,
        peerset_tx.clone(),
        bans_rx,
        Vec::new(),
    );
    let listen_task_handle = tokio::spawn(listen_fut);

    // Open inbound connections.
    let mut outbound_task_handles = Vec::new();
    for _ in 0..over_limit_connections {
        let outbound_fut = async move {
            let outbound_result = TcpStream::connect(listen_addr).await;
            // Let other tasks run before we block on reading.
            tokio::task::yield_now().await;

            if let Ok(mut outbound_stream) = outbound_result {
                // A held-open handshake sends one byte; rejection or disconnection sends EOF.
                let read_result = outbound_stream.read_exact(&mut [0]).await;
                debug!(?read_result, "inbound listener processed test connection");
                Some(outbound_stream)
            } else {
                // If the connection is closed quickly, we might get errors here.
                debug!(
                    ?outbound_result,
                    "outbound connection error in inbound listener test"
                );
                None
            }
        };

        let outbound_task_handle = tokio::spawn(outbound_fut);
        outbound_task_handles.push(outbound_task_handle);
    }

    // Keep accepted connections open until all attempts have reached the listener.
    let _outbound_connections = tokio::time::timeout(LISTENER_TEST_TIMEOUT, async {
        let mut connections = Vec::new();
        for outbound_task_handle in outbound_task_handles {
            connections.push(
                outbound_task_handle
                    .await
                    .expect("outbound connection task should not panic"),
            );
        }
        connections
    })
    .await
    .expect("the listener should handshake or reject every test connection");

    // Stop the listener and check that it did not panic or fail.
    listen_task_handle.abort();
    let listen_result = listen_task_handle.await;
    assert!(
        matches!(&listen_result, Err(e) if e.is_cancelled()),
        "unexpected error or panic in inbound peer listener task: {listen_result:?}",
    );

    (config, peerset_rx)
}

/// Initialize a task that connects to `peer_count` initial peers using the
/// given connector.
///
/// Connects to IP addresses in the IPv4 localhost range.
/// Does not open a local listener port.
///
/// Returns the initial peers task [`JoinHandle`], the peer set receiver,
/// and the address book updater task join handle.
async fn spawn_add_initial_peers<C>(
    peer_count: usize,
    outbound_connector: C,
) -> (
    JoinHandle<Result<InitialConnections, BoxError>>,
    mpsc::Receiver<DiscoveredPeer>,
    JoinHandle<Result<(), BoxError>>,
)
where
    C: Service<
            OutboundConnectorRequest,
            Response = (PeerSocketAddr, peer::Client),
            Error = BoxError,
        > + Clone
        + Send
        + 'static,
    C::Future: Send + 'static,
{
    // Create a list of dummy IPs and initialize a config using them as the
    // initial peers.
    let mut peers = IndexSet::new();
    for address_number in 0..peer_count {
        peers.insert(
            SocketAddr::new(Ipv4Addr::new(127, 1, 1, address_number as _).into(), 1).to_string(),
        );
    }

    // This address isn't actually bound - it just gets passed to the address book.
    let unused_v4 = "0.0.0.0:0".parse().unwrap();

    let config = Config {
        initial_mainnet_peers: peers,
        // We want exactly the above list of peers, without any cached peers.
        cache_dir: CacheDir::disabled(),

        network: Network::Mainnet,
        listen_addr: unused_v4,

        ..Config::default()
    };

    let (peerset_tx, peerset_rx) = mpsc::channel::<DiscoveredPeer>(peer_count + 1);

    let (
        _address_book,
        _bans_receiver,
        _address_book_updater,
        address_book_service,
        _address_metrics,
        address_book_updater_guard,
    ) = AddressBookUpdater::spawn(&config, unused_v4);

    let add_fut = add_initial_peers(config, outbound_connector, peerset_tx, address_book_service);
    let add_task_handle = tokio::spawn(add_fut);

    (add_task_handle, peerset_rx, address_book_updater_guard)
}

/// Check that misbehaviour reports sent while a flush is waiting on the address book
/// updater are received, rather than filling up the channel and being dropped.
#[tokio::test]
async fn misbehavior_reports_are_received_during_flush() {
    let _init_guard = zebra_test::init();
    tokio::time::pause();

    const CHANNEL_SIZE: usize = 4;
    const FLUSH_INTERVAL: Duration = Duration::from_millis(100);

    let (misbehavior_tx, misbehavior_rx) = tokio::sync::mpsc::channel(CHANNEL_SIZE);

    // A full address book channel, which nothing reads until the end of the test,
    // makes the flush wait.
    let (address_book_updater, mut address_book_rx) = change_channel(1);

    let batch_task = tokio::spawn(batch_misbehavior_updates(
        misbehavior_rx,
        address_book_updater,
        FLUSH_INTERVAL,
    ));

    let report = |port| {
        MisbehaviorReport::new(
            PeerSocketAddr::from(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port)),
            1,
            "test",
        )
    };

    // The first flush sends one of these updates, then waits to send the other one.
    misbehavior_tx.send(report(1)).await.unwrap();
    misbehavior_tx.send(report(2)).await.unwrap();
    tokio::time::sleep(FLUSH_INTERVAL * 2).await;

    // Verification code uses `try_send()`, which fails if the channel is full.
    for _ in 0..CHANNEL_SIZE * 3 {
        misbehavior_tx
            .try_send(report(3))
            .expect("the batch task should keep receiving while it waits to flush");
        tokio::task::yield_now().await;
    }

    // Unblock the flush, then wait for the next one, which has all the reports for peer 3.
    let mut updates = 0;
    while tokio::time::timeout(FLUSH_INTERVAL * 3, address_book_rx.recv())
        .await
        .is_ok_and(|update| update.is_some())
    {
        updates += 1;
    }

    assert_eq!(updates, 3, "expected one address book update for each peer");

    drop(misbehavior_tx);
    batch_task.await.expect("batch task should not panic");
}

/// Check that a misbehaviour report that bans a peer is sent to the address book right away,
/// once per peer and flush interval, and that other reports still wait for the next flush.
///
/// A peer that serves a forged body for a block that only it advertised would otherwise keep
/// getting the requests for that block until the next flush (GHSA-g9rc-89v4-hhvf).
#[tokio::test]
async fn ban_reports_are_sent_before_the_next_flush() {
    let _init_guard = zebra_test::init();
    tokio::time::pause();

    const FLUSH_INTERVAL: Duration = Duration::from_secs(60 * 60);
    const SHORT_WAIT: Duration = Duration::from_secs(1);

    let (misbehavior_tx, misbehavior_rx) = tokio::sync::mpsc::channel(10);
    let (address_book_updater, mut address_book_rx) = change_channel(10);

    let batch_task = tokio::spawn(batch_misbehavior_updates(
        misbehavior_rx,
        address_book_updater,
        FLUSH_INTERVAL,
    ));

    let report = |port, score| {
        MisbehaviorReport::new(
            PeerSocketAddr::from(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port)),
            score,
            "test",
        )
    };

    /// Returns the number of updates received before `SHORT_WAIT` passes without one. The wait is
    /// much shorter than the flush interval, so only an early update arrives in time.
    async fn early_updates<T>(address_book_rx: &mut tokio::sync::mpsc::Receiver<T>) -> usize {
        let mut updates = 0;
        while tokio::time::timeout(SHORT_WAIT, address_book_rx.recv())
            .await
            .is_ok_and(|update| update.is_some())
        {
            updates += 1;
        }
        updates
    }

    // Let the interval's immediate first tick pass, so the next flush is a whole interval away.
    tokio::time::sleep(SHORT_WAIT).await;

    misbehavior_tx
        .send(report(1, constants::MAX_PEER_MISBEHAVIOR_SCORE))
        .await
        .unwrap();
    assert_eq!(
        early_updates(&mut address_book_rx).await,
        1,
        "a ban should be sent right away"
    );

    misbehavior_tx.send(report(2, 1)).await.unwrap();
    misbehavior_tx
        .send(report(1, constants::MAX_PEER_MISBEHAVIOR_SCORE))
        .await
        .unwrap();
    assert_eq!(
        early_updates(&mut address_book_rx).await,
        0,
        "other reports, and a second ban for the same peer, should wait for the next flush"
    );

    misbehavior_tx
        .send(report(3, constants::MAX_PEER_MISBEHAVIOR_SCORE))
        .await
        .unwrap();
    assert_eq!(
        early_updates(&mut address_book_rx).await,
        1,
        "a ban for another peer should be sent right away"
    );

    tokio::time::sleep(FLUSH_INTERVAL).await;
    assert_eq!(
        early_updates(&mut address_book_rx).await,
        2,
        "the flush should send the waiting reports for peers 1 and 2"
    );

    drop(misbehavior_tx);
    batch_task.await.expect("batch task should not panic");
}
