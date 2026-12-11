//! Fixed test cases for peer handshakes.

use tower::{service_fn, ServiceExt};

use crate::{address_book_updater, peer_set::ActiveConnectionCounter};

use super::super::*;

/// The timeout for each handshake test.
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

#[test]
fn serialization_error_metric_labels_ignore_details() {
    for detail in ["first error detail", "second error detail"] {
        let error = SerializationError::from(std::io::Error::other(detail));
        assert_eq!(serialization_error_metric_label(&error), "io");
        assert_eq!(
            serialization_error_metric_label(&SerializationError::Parse(detail)),
            "parse",
        );
    }
}

/// Spawns a scripted remote peer on `remote_stream` that answers a handshake with a version
/// message advertising `remote_services`, then a verack.
fn spawn_remote_peer(
    remote_stream: tokio::io::DuplexStream,
    network: &Network,
    remote_services: PeerServices,
) -> tokio::task::JoinHandle<()> {
    let mut remote_conn = Framed::new(
        remote_stream,
        Codec::builder().for_network(network).finish(),
    );

    tokio::spawn(async move {
        // Wait for the local version message.
        loop {
            match remote_conn.next().await {
                Some(Ok(Message::Version(_))) => break,
                Some(Ok(_)) => continue,
                Some(Err(_)) | None => return,
            }
        }

        let listen_addr: SocketAddr = "127.0.0.1:8233".parse().unwrap();
        let remote_version = VersionMessage {
            version: constants::CURRENT_NETWORK_PROTOCOL_VERSION,
            services: remote_services,
            timestamp: Utc::now(),
            address_recv: AddrInVersion::new(listen_addr, PeerServices::NODE_NETWORK),
            address_from: AddrInVersion::new(listen_addr, remote_services),
            nonce: Nonce::default(),
            user_agent: "/test-remote/".to_string(),
            start_height: block::Height(0),
            relay: false,
        };

        if remote_conn.send(remote_version.into()).await.is_err() {
            return;
        }
        if remote_conn.send(Message::Verack).await.is_err() {
            return;
        }

        // Drain messages until the local side closes the connection.
        while let Some(msg) = remote_conn.next().await {
            if msg.is_err() {
                return;
            }
        }
    })
}

/// Negotiates a handshake with a scripted remote peer advertising `remote_services`,
/// on a connection with the given `connected_addr` direction, with the local node's sync
/// state taken from `chain_tip`.
///
/// [`NoChainTip`] means the local node is still syncing; use a
/// [`MockChainTip`](zebra_chain::chain_tip::mock::MockChainTip) with an estimated distance of
/// zero for a node at the network tip.
async fn negotiate_with_remote_services(
    connected_addr: ConnectedAddr,
    remote_services: PeerServices,
    chain_tip: impl ChainTip + Clone + Send + 'static,
) -> Result<Arc<ConnectionInfo>, HandshakeError> {
    let network = Network::Mainnet;
    let config = Config {
        network: network.clone(),
        ..Config::default()
    };

    let (local_stream, remote_stream) = tokio::io::duplex(65536);
    let remote_peer = spawn_remote_peer(remote_stream, &network, remote_services);

    let mut local_conn = Framed::new(
        local_stream,
        Codec::builder().for_network(&network).finish(),
    );

    let result = timeout(
        TEST_TIMEOUT,
        negotiate_version(
            &mut local_conn,
            &connected_addr,
            config,
            Arc::new(futures::lock::Mutex::new(IndexSet::new())),
            "/test-local/".to_string(),
            PeerServices::NODE_NETWORK,
            false,
            MinimumPeerVersion::new(chain_tip, &network),
        ),
    )
    .await
    .expect("handshake must not time out");

    remote_peer.abort();

    result
}

/// Returns a [`ChainTip`] that reports the local node as being at the network tip,
/// and the sender that keeps it alive.
fn chain_tip_at_network_tip() -> (
    zebra_chain::chain_tip::mock::MockChainTip,
    zebra_chain::chain_tip::mock::MockChainTipSender,
) {
    let (chain_tip, sender) = zebra_chain::chain_tip::mock::MockChainTip::new();
    sender.send_best_tip_height(block::Height(3_000_000));
    sender.send_best_tip_block_time(chrono::Utc::now());
    (chain_tip, sender)
}

/// While syncing, outbound direct handshakes must reject peers that don't advertise
/// `NODE_NETWORK`.
#[tokio::test]
async fn outbound_direct_rejects_non_serving_peer_while_syncing() {
    let _init_guard = zebra_test::init();

    let connected_addr = ConnectedAddr::new_outbound_direct("127.0.0.1:8233".parse().unwrap());
    let result =
        negotiate_with_remote_services(connected_addr, PeerServices::empty(), NoChainTip).await;

    assert!(
        matches!(
            result,
            Err(HandshakeError::MissingRequiredServices { services }) if services.is_empty()
        ),
        "expected MissingRequiredServices, got: {result:?}",
    );
}

/// While syncing, outbound handshakes must reject pruned peers, even though they advertise
/// `NODE_NETWORK`.
#[tokio::test]
async fn outbound_direct_rejects_pruned_peer_while_syncing() {
    let _init_guard = zebra_test::init();

    let pruned = PeerServices::NODE_NETWORK | PeerServices::NODE_PRUNED;
    let connected_addr = ConnectedAddr::new_outbound_direct("127.0.0.1:8233".parse().unwrap());
    let result = negotiate_with_remote_services(connected_addr, pruned, NoChainTip).await;

    assert!(
        matches!(
            result,
            Err(HandshakeError::MissingRequiredServices { services }) if services == pruned
        ),
        "expected MissingRequiredServices, got: {result:?}",
    );
}

/// While syncing, outbound proxy handshakes must reject peers that don't advertise
/// `NODE_NETWORK`.
#[tokio::test]
async fn outbound_proxy_rejects_non_serving_peer_while_syncing() {
    let _init_guard = zebra_test::init();

    let connected_addr = ConnectedAddr::new_outbound_proxy(
        "127.0.0.1:9050".parse().unwrap(),
        "127.0.0.1:32000".parse().unwrap(),
    );
    let result =
        negotiate_with_remote_services(connected_addr, PeerServices::empty(), NoChainTip).await;

    assert!(
        matches!(
            result,
            Err(HandshakeError::MissingRequiredServices { services }) if services.is_empty()
        ),
        "expected MissingRequiredServices, got: {result:?}",
    );
}

/// Inbound handshakes must accept non-serving peers without advertising their listeners as
/// full nodes.
#[tokio::test]
async fn inbound_direct_preserves_non_serving_peer_services() {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let handshake = Handshake::builder()
        .with_config(Config {
            network: network.clone(),
            ..Config::default()
        })
        .with_inbound_service(service_fn(|_req| async move {
            Ok::<Response, BoxError>(Response::Nil)
        }))
        .finish()
        .expect("provided mandatory builder parameters");

    let (local_stream, remote_stream) = tokio::io::duplex(65536);
    let remote_peer = spawn_remote_peer(remote_stream, &network, PeerServices::empty());
    let connected_addr = ConnectedAddr::new_inbound_direct("127.0.0.1:32000".parse().unwrap());
    let connection_tracker = ActiveConnectionCounter::new_counter().track_connection();

    let mut client = timeout(
        TEST_TIMEOUT,
        handshake.oneshot(HandshakeRequest {
            data_stream: local_stream,
            connected_addr,
            connection_tracker,
        }),
    )
    .await
    .expect("handshake must not time out")
    .expect("inbound handshake with a non-serving peer succeeds");

    let response = timeout(TEST_TIMEOUT, (&mut client).oneshot(Request::Peers))
        .await
        .expect("cached peer addresses must not time out")
        .expect("handshake-derived addresses are available");
    remote_peer.abort();

    let Response::Peers(addrs) = response else {
        panic!("expected handshake-derived peer addresses");
    };
    assert!(!addrs.is_empty());
    for addr in addrs {
        assert_eq!(addr.services(), Some(PeerServices::empty()));
    }
}

/// Isolated handshakes must accept peers that don't advertise `NODE_NETWORK`.
#[tokio::test]
async fn isolated_accepts_non_serving_peer() {
    let _init_guard = zebra_test::init();

    let connected_addr = ConnectedAddr::new_isolated();
    let result =
        negotiate_with_remote_services(connected_addr, PeerServices::empty(), NoChainTip).await;

    result.expect("isolated handshake with a non-serving peer succeeds");
}

/// At or near the network tip, outbound handshakes must accept peers that don't advertise
/// `NODE_NETWORK`, so Zebra can peer with pruned nodes that serve recent blocks.
#[tokio::test]
async fn outbound_direct_accepts_non_serving_peer_at_tip() {
    let _init_guard = zebra_test::init();

    let (chain_tip, _sender) = chain_tip_at_network_tip();
    let connected_addr = ConnectedAddr::new_outbound_direct("127.0.0.1:8233".parse().unwrap());
    let result =
        negotiate_with_remote_services(connected_addr, PeerServices::empty(), chain_tip).await;

    let connection_info =
        result.expect("outbound handshake with a non-serving peer at the network tip succeeds");
    assert_eq!(connection_info.remote.services, PeerServices::empty());
}

/// Outbound handshakes must accept peers that advertise `NODE_NETWORK`.
#[tokio::test]
async fn outbound_direct_accepts_serving_peer() {
    let _init_guard = zebra_test::init();

    let connected_addr = ConnectedAddr::new_outbound_direct("127.0.0.1:8233".parse().unwrap());
    let result =
        negotiate_with_remote_services(connected_addr, PeerServices::NODE_NETWORK, NoChainTip)
            .await;

    let connection_info = result.expect("outbound handshake with a serving peer succeeds");
    assert_eq!(connection_info.remote.services, PeerServices::NODE_NETWORK);
}

/// A rejected non-serving outbound peer must NOT have its advertised services recorded by the
/// handshake: the rejection only applies while syncing, and storing non-serving services would
/// permanently exclude the peer from outbound connections, so it could never be dialed once
/// the node reaches the network tip. The crawler records a plain retryable failure instead.
#[tokio::test]
async fn rejected_non_serving_peer_is_not_recorded_with_services() {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let config = Config {
        network: network.clone(),
        ..Config::default()
    };

    let (address_book_tx, mut address_book_rx) = address_book_updater::change_channel(10);

    let handshake = Handshake::builder()
        .with_config(config)
        .with_inbound_service(service_fn(|_req| async move {
            Ok::<Response, BoxError>(Response::Nil)
        }))
        .with_user_agent("/test-local/".to_string())
        .with_latest_chain_tip(NoChainTip)
        .with_address_book_updater(address_book_tx)
        .finish()
        .expect("provided mandatory builder parameters");

    let (local_stream, remote_stream) = tokio::io::duplex(65536);
    let remote_peer = spawn_remote_peer(remote_stream, &network, PeerServices::empty());

    let book_addr: PeerSocketAddr = "127.0.0.1:8233".parse().unwrap();
    let connected_addr = ConnectedAddr::new_outbound_direct(book_addr);
    let connection_tracker = ActiveConnectionCounter::new_counter().track_connection();

    let result = timeout(
        TEST_TIMEOUT,
        handshake.oneshot(HandshakeRequest {
            data_stream: local_stream,
            connected_addr,
            connection_tracker,
        }),
    )
    .await
    .expect("handshake must not time out");

    remote_peer.abort();

    assert!(
        result.is_err(),
        "outbound handshake with a non-serving peer must fail",
    );

    // Any address book update would have been sent before the handshake future returned, so
    // an empty channel here means the handshake recorded nothing for the rejected peer.
    assert!(
        address_book_rx.try_recv().is_err(),
        "unexpected address book update from a rejected handshake for {book_addr}",
    );
}

/// Dropping an established [`Client`] (for example when `disconnect_from_ineligible_peers`
/// drops pre-upgrade peers at Mainnet NU8 `170_210` activation) must immediately transition
/// the peer out of `PeerAddrState::Responded` in the [`AddressBook`], rather than aborting
/// the heartbeat task before `MetaAddr::new_shutdown` is sent and leaving the peer in
/// `recently_live_peers` for `MIN_PEER_RECONNECTION_DELAY` (119s).
#[tokio::test]
async fn dropping_client_immediately_marks_peer_shut_down_in_address_book() {
    use crate::{
        address_book::AddressBook,
        address_book_peers::AddressBookPeers,
        address_book_updater::{
            AddressBookRequest, AddressBookResponse, AddressBookUpdater, MIN_CHANNEL_SIZE,
        },
        PeerAddrState,
    };

    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let config = Config {
        network: network.clone(),
        ..Config::default()
    };

    let address_book = AddressBook::new(
        "0.0.0.0:0".parse().unwrap(),
        &network,
        constants::DEFAULT_MAX_CONNS_PER_IP,
        Span::none(),
    );
    let (
        shared_address_book,
        _bans_receiver,
        address_book_tx,
        address_book_service,
        _address_metrics,
        _updater_guard,
    ) = AddressBookUpdater::spawn_with_address_book(address_book, MIN_CHANNEL_SIZE);

    let handshake = Handshake::builder()
        .with_config(config)
        .with_inbound_service(service_fn(|_req| async move {
            Ok::<Response, BoxError>(Response::Nil)
        }))
        .with_user_agent("/test-local/".to_string())
        .with_latest_chain_tip(NoChainTip)
        .with_address_book_updater(address_book_tx)
        .finish()
        .expect("provided mandatory builder parameters");

    for connected_addr in [
        ConnectedAddr::new_outbound_direct("198.51.100.10:8233".parse().unwrap()),
        ConnectedAddr::new_inbound_direct("198.51.100.11:45000".parse().unwrap()),
        ConnectedAddr::new_isolated(),
    ] {
        let (local_stream, remote_stream) = tokio::io::duplex(65536);
        let remote_peer = spawn_remote_peer(remote_stream, &network, PeerServices::NODE_NETWORK);
        let connection_tracker = ActiveConnectionCounter::new_counter().track_connection();

        let client = timeout(
            TEST_TIMEOUT,
            handshake.clone().oneshot(HandshakeRequest {
                data_stream: local_stream,
                connected_addr,
                connection_tracker,
            }),
        )
        .await
        .expect("handshake must not time out")
        .expect("handshake with a serving peer succeeds");

        // Flush the updater queue so the `UpdateConnected` event has been applied.
        let _ = address_book_service
            .clone()
            .oneshot(AddressBookRequest::ReadyPeerCount)
            .await
            .expect("address book updater is running");
        tokio::task::yield_now().await;

        if let Some(book_addr) = connected_addr.get_address_book_addr() {
            assert_eq!(
                shared_address_book
                    .lock()
                    .unwrap()
                    .get(book_addr)
                    .map(|entry| entry.last_connection_state()),
                Some(PeerAddrState::Responded),
                "connected peer {book_addr} must enter Responded state",
            );
            assert!(
                shared_address_book
                    .recently_live_peers(Utc::now())
                    .iter()
                    .any(|entry| entry.addr() == book_addr),
                "connected peer {book_addr} must appear in recently_live_peers",
            );
        }

        std::mem::drop(client);
        remote_peer.abort();

        // Let the address book updater task drain the queued shutdown change.
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        let response = address_book_service
            .clone()
            .oneshot(AddressBookRequest::ReadyPeerCount)
            .await
            .expect("address book updater is running");
        assert!(matches!(response, AddressBookResponse::ReadyPeerCount(_)));

        if let Some(book_addr) = connected_addr.get_address_book_addr() {
            let entry = shared_address_book
                .lock()
                .unwrap()
                .get(book_addr)
                .expect("shut-down peer remains in the address book");
            assert_eq!(
                entry.last_connection_state(),
                PeerAddrState::Failed,
                "shutting down Client for {book_addr} must immediately leave Responded",
            );
            assert!(
                !shared_address_book
                    .recently_live_peers(Utc::now())
                    .iter()
                    .any(|entry| entry.addr() == book_addr),
                "shut-down peer {book_addr} must not stay in recently_live_peers for 119s",
            );
        } else {
            assert!(
                shared_address_book
                    .recently_live_peers(Utc::now())
                    .is_empty(),
                "isolated connections must not record entries in the address book",
            );
        }
    }
}
