//! Consumer-visible eligibility and scheduling regressions from the auxiliary review.

use std::task::{Context, Poll};

use super::*;

#[test]
fn upgrade_admission_replaces_outdated_ready_ipv4_peer() {
    assert_upgrade_admission(
        "127.0.0.1:1",
        "127.0.0.1:2",
        Version::min_remote_for_height(&Network::Mainnet, None),
        false,
    );
}

#[test]
fn upgrade_admission_replaces_outdated_ready_ipv6_peer() {
    assert_upgrade_admission(
        "[2001:db8::1]:1",
        "[2001:db8::2]:2",
        Version::min_remote_for_height(&Network::Mainnet, None),
        false,
    );
}

#[test]
fn upgrade_admission_replaces_outdated_busy_ipv4_peer() {
    assert_upgrade_admission(
        "127.0.0.1:1",
        "127.0.0.1:2",
        Version::min_remote_for_height(&Network::Mainnet, None),
        true,
    );
}

#[test]
fn upgrade_admission_replaces_outdated_busy_ipv6_peer() {
    assert_upgrade_admission(
        "[2001:db8::1]:1",
        "[2001:db8::2]:2",
        Version::min_remote_for_height(&Network::Mainnet, None),
        true,
    );
}

#[test]
fn upgrade_admission_preserves_eligible_ipv4_peer() {
    assert_upgrade_admission(
        "127.0.0.1:1",
        "127.0.0.1:2",
        CURRENT_NETWORK_PROTOCOL_VERSION,
        false,
    );
}

#[test]
fn upgrade_admission_preserves_eligible_ipv6_peer() {
    assert_upgrade_admission(
        "[2001:db8::1]:1",
        "[2001:db8::2]:2",
        CURRENT_NETWORK_PROTOCOL_VERSION,
        false,
    );
}

/// Admission must reclaim obsolete connections' group slots, but retain eligible occupants.
fn assert_upgrade_admission(
    old_addr: &str,
    replacement_addr: &str,
    old_version: Version,
    busy: bool,
) {
    let (runtime, _init_guard) = zebra_test::init_async();
    let _guard = runtime.enter();

    let old_addr: PeerSocketAddr = old_addr.parse().unwrap();
    let replacement_addr: PeerSocketAddr = replacement_addr.parse().unwrap();
    let (old, mut old_handle) = ClientTestHarness::build()
        .with_version(old_version)
        .finish();
    let (replacement, mut replacement_handle) = ClientTestHarness::build()
        .with_version(CURRENT_NETWORK_PROTOCOL_VERSION)
        .finish();
    let (mut discovery_tx, discovery) = mpsc::channel(1);
    discovery_tx
        .try_send(Ok::<_, BoxError>(Change::Insert(old_addr, old.into())))
        .expect("discovery channel has room for the initial connection");
    let (minimum, best_tip) = MinimumPeerVersion::with_mock_chain_tip(&Network::Mainnet);
    let (mut peers, _peer_guard) = PeerSetBuilder::new()
        .with_discover(discovery)
        .with_minimum_peer_version(minimum)
        .max_conns_per_ip(1)
        .build();

    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(matches!(peers.poll_ready(&mut cx), Poll::Ready(Ok(()))));
    assert!(old_handle.wants_connection_heartbeats());

    // Keep the responses alive and leave the real client request channel undrained.
    // Two queued requests fill the mock channel, making the old client unready.
    let mut pending_responses = Vec::new();
    if busy {
        for _ in 0..2 {
            assert!(matches!(peers.poll_ready(&mut cx), Poll::Ready(Ok(()))));
            pending_responses.push(peers.call(Request::Peers));
        }
        assert!(peers.poll_ready(&mut cx).is_pending());
        assert!(peers.cancel_handles.contains_key(&old_addr));
    }

    // The old connection must already occupy its group slot when the upgrade activates.
    best_tip.send_best_tip_height(NetworkUpgrade::Nu6_3.activation_height(&Network::Mainnet));
    let minimum = peers.minimum_peer_version.current();
    assert!(
        minimum > Version::min_remote_for_height(&Network::Mainnet, None),
        "the selected upgrade must raise the minimum protocol version",
    );
    let old_is_eligible = old_version >= minimum;
    discovery_tx
        .try_send(Ok(Change::Insert(replacement_addr, replacement.into())))
        .expect("discovery channel has room for the replacement");
    let readiness = peers.poll_ready(&mut cx);

    assert_eq!(
        old_handle.wants_connection_heartbeats(),
        old_is_eligible,
        "the upgrade must disconnect only the obsolete occupant",
    );
    assert_eq!(
        replacement_handle.wants_connection_heartbeats(),
        !old_is_eligible,
        "an obsolete occupant must not block replacement admission; an eligible occupant must still enforce the group limit",
    );
    assert!(
        matches!(readiness, Poll::Ready(Ok(()))),
        "the admitted connection must be ready to serve requests: {readiness:?}",
    );
    let _response = peers.call(Request::Peers);
    let admitted_handle = if old_is_eligible {
        &mut old_handle
    } else {
        &mut replacement_handle
    };
    assert_eq!(received_request(admitted_handle), Some(Request::Peers));
}

#[test]
fn outdated_canceled_future_preserves_same_address_replacement() {
    let (runtime, _init_guard) = zebra_test::init_async();
    let _guard = runtime.enter();

    let addr: PeerSocketAddr = "127.0.0.1:1".parse().unwrap();
    let outdated_version = Version::min_remote_for_height(&Network::Mainnet, None);
    let (outdated, mut outdated_handle) = ClientTestHarness::build()
        .with_version(outdated_version)
        .finish();
    let (replacement, mut replacement_handle) = ClientTestHarness::build()
        .with_version(CURRENT_NETWORK_PROTOCOL_VERSION)
        .finish();
    let discovery = stream::iter([
        Ok::<_, BoxError>(Change::Insert(addr, outdated.into())),
        Ok(Change::Insert(addr, replacement.into())),
    ])
    .chain(stream::pending());
    let (mut minimum, best_tip) = MinimumPeerVersion::with_mock_chain_tip(&Network::Mainnet);
    best_tip.send_best_tip_height(NetworkUpgrade::Nu6_3.activation_height(&Network::Mainnet));
    assert!(minimum.current() > outdated_version);
    let (mut peers, _peer_guard) = PeerSetBuilder::new()
        .with_discover(discovery)
        .with_minimum_peer_version(minimum)
        .build();

    // Admit both connections before polling either canceled or ready future.
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(matches!(peers.poll_ready(&mut cx), Poll::Ready(Ok(()))));
    assert!(peers.ready_services.contains_key(&addr));
    assert!(!outdated_handle.wants_connection_heartbeats());
    assert!(replacement_handle.wants_connection_heartbeats());

    let _response = peers.call(Request::Peers);
    assert_eq!(
        received_request(&mut replacement_handle),
        Some(Request::Peers),
    );
}

#[test]
fn outdated_call_rejects_late_find_stalls_before_replacement() {
    let (runtime, _init_guard) = zebra_test::init_async();
    let _guard = runtime.enter();
    tokio::time::pause();

    let addr: PeerSocketAddr = "127.0.0.1:1".parse().unwrap();
    let outdated_version = Version::min_remote_for_height(&Network::Mainnet, None);
    let (outdated, mut outdated_handle) = ClientTestHarness::build()
        .with_version(outdated_version)
        .finish();
    let (mut discovery_tx, discovery) = futures::channel::mpsc::channel(1);
    discovery_tx
        .try_send(Ok::<_, BoxError>(Change::Insert(addr, outdated.into())))
        .expect("discovery channel has room");
    let (minimum, best_tip) = MinimumPeerVersion::with_mock_chain_tip(&Network::Mainnet);
    let (mut peers, _peer_guard) = PeerSetBuilder::new()
        .with_discover(discovery)
        .with_minimum_peer_version(minimum)
        .build();

    runtime.block_on(async {
        let find = find_requests_and_responses()[0].0.clone();
        for _ in 0..FIND_RESPONSE_STALL_THRESHOLD - 1 {
            assert!(respond_to_request(
                &mut peers,
                &mut outdated_handle,
                find.clone(),
                Err(PeerError::ConnectionReceiveTimeout.into()),
            )
            .await
            .is_err());
        }

        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(matches!(peers.poll_ready(&mut cx), Poll::Ready(Ok(()))));
        assert!(outdated_handle.wants_connection_heartbeats());

        // Keep one earlier response pending while the client becomes ready for another call.
        let late_response = peers.call(find.clone());
        let late_request = outdated_handle
            .try_to_receive_outbound_client_request()
            .request()
            .expect("the old connection received the find request");
        assert_eq!(late_request.request, find);
        assert!(matches!(peers.poll_ready(&mut cx), Poll::Ready(Ok(()))));

        // Raise the minimum after readiness so the call cancels the now-outdated connection.
        best_tip.send_best_tip_height(NetworkUpgrade::Nu6_3.activation_height(&Network::Mainnet));
        let _response = peers.call(Request::Peers);
        assert!(!peers.cancel_handles.contains_key(&addr));

        // Complete the old response after cancellation, before readiness can prune its identity.
        late_request
            .tx
            .send(Err(PeerError::ConnectionReceiveTimeout.into()))
            .expect("the old response is still pending");
        assert!(timeout(Duration::from_secs(10), late_response)
            .await
            .expect("the old response must not hang")
            .is_err());
        assert!(peers.poll_ready(&mut cx).is_pending());
        assert!(!outdated_handle.wants_connection_heartbeats());

        let (replacement, mut replacement_handle) = ClientTestHarness::build()
            .with_version(CURRENT_NETWORK_PROTOCOL_VERSION)
            .finish();
        discovery_tx
            .try_send(Ok(Change::Insert(addr, replacement.into())))
            .expect("discovery channel has room");
        for _ in 0..FIND_RESPONSE_STALL_THRESHOLD - 1 {
            assert!(respond_to_request(
                &mut peers,
                &mut replacement_handle,
                find.clone(),
                Err(PeerError::ConnectionReceiveTimeout.into()),
            )
            .await
            .is_err());
        }
        let _ = peers.poll_ready(&mut cx);
        assert!(
            replacement_handle.wants_connection_heartbeats(),
            "the replacement must not inherit the outdated connection's find failures",
        );
    });
}

#[test]
fn queued_block_ignores_banned_or_outdated_busy_peer() {
    let (runtime, _init_guard) = zebra_test::init_async();
    let _guard = runtime.enter();
    tokio::time::pause();

    runtime.block_on(async {
        for (ban, fallback_missing) in [(true, false), (false, false), (true, true), (false, true)]
        {
            let serving_addr: PeerSocketAddr = "127.0.0.1:1".parse().unwrap();
            let fallback_addr: PeerSocketAddr = "127.0.0.2:1".parse().unwrap();
            let (serving, _serving_handle) = ClientTestHarness::build()
                .with_version(Version::min_remote_for_height(&Network::Mainnet, None))
                .with_services(PeerServices::NODE_NETWORK)
                .finish();
            let (fallback, mut fallback_handle) = ClientTestHarness::build()
                .with_version(CURRENT_NETWORK_PROTOCOL_VERSION)
                .with_services(PeerServices::empty())
                .finish();
            let discovery = stream::iter([
                Ok::<_, BoxError>(Change::Insert(serving_addr, serving.into())),
                Ok(Change::Insert(fallback_addr, fallback.into())),
            ])
            .chain(stream::pending());
            let (minimum, best_tip) = MinimumPeerVersion::with_mock_chain_tip(&Network::Mainnet);
            let (mut peers, mut peer_guard) = PeerSetBuilder::new()
                .with_discover(discovery)
                .with_minimum_peer_version(minimum)
                .build();
            let (bans_tx, bans_rx) = watch::channel(crate::BanList::default());
            peers.bans_receiver = bans_rx;
            let _busy = make_serving_peer_busy(&mut peers, serving_addr).await;
            if fallback_missing {
                send_inventory(
                    &mut peer_guard,
                    InventoryStatus::new_missing(
                        InventoryHash::Block(block::Hash([2; 32])),
                        fallback_addr,
                    ),
                );
            }
            let download = peers.ready().await.unwrap().call(block_request(2));
            assert_eq!(peers.queued_inv_requests.len(), 1);

            if ban {
                bans_tx.send_modify(|bans| {
                    bans.ban(serving_addr.ip());
                });
            } else {
                best_tip.send_best_tip_height(
                    NetworkUpgrade::Nu6_3.activation_height(&Network::Mainnet),
                );
            }
            timeout(INVENTORY_BUSY_PEER_WAIT_TIMEOUT / 4, peers.ready())
                .await
                .expect("eligibility changes must reconsider the existing queue promptly")
                .expect("fallback remains ready");
            assert!(peers.queued_inv_requests.is_empty());
            if fallback_missing {
                assert_not_found_registry(
                    download
                        .now_or_never()
                        .expect("no eligible candidate must refuse the queued request immediately"),
                );
                assert_eq!(received_request(&mut fallback_handle), None);
            } else {
                assert_eq!(
                    received_request(&mut fallback_handle),
                    Some(block_request(2)),
                    "removing a busy candidate must reroute the queued request (ban={ban})"
                );
            }
        }
    });
}

/// Drain a real client channel when scheduling wakes it. This deterministically models the
/// connection task dequeuing the first find between the peer set's two readiness passes.
struct DrainOnWake {
    outer: std::task::Waker,
    client: std::sync::Arc<tokio::sync::Mutex<ClientTestHarness>>,
    received: std::sync::Arc<tokio::sync::Mutex<Vec<crate::peer::ReceivedClientRequest>>>,
}

impl std::task::Wake for DrainOnWake {
    fn wake(self: std::sync::Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &std::sync::Arc<Self>) {
        if let Ok(mut client) = self.client.try_lock() {
            while let Some(request) = client.take_request() {
                self.received
                    .try_lock()
                    .expect("test request log is not locked across awaits")
                    .push(request);
            }
        }
        self.outer.wake_by_ref();
    }
}

struct DrainBetweenPolls<S> {
    inner: S,
    client: std::sync::Arc<tokio::sync::Mutex<ClientTestHarness>>,
    received: std::sync::Arc<tokio::sync::Mutex<Vec<crate::peer::ReceivedClientRequest>>>,
}

impl<S: Service<Request>> Service<Request> for DrainBetweenPolls<S> {
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        let waker = std::task::Waker::from(std::sync::Arc::new(DrainOnWake {
            outer: cx.waker().clone(),
            client: self.client.clone(),
            received: self.received.clone(),
        }));
        self.inner
            .poll_ready(&mut std::task::Context::from_waker(&waker))
    }

    fn call(&mut self, request: Request) -> Self::Future {
        self.inner.call(request)
    }
}

#[test]
fn queued_find_priority_survives_second_readiness_pass() {
    let (runtime, _init_guard) = zebra_test::init_async();
    let _guard = runtime.enter();
    tokio::time::pause();

    runtime.block_on(async {
        let (mut peers, _guard, addrs, mut handles, _) =
            peer_set_with_services(&SERVING_AND_NON_SERVING);
        let _busy = make_serving_peer_busy(&mut peers, addrs[0]).await;
        let find = find_requests_and_responses()[0].0.clone();
        let mut pending = Vec::new();
        for _ in 0..2 {
            pending.push(
                peers
                    .ready()
                    .await
                    .expect("fallback is ready")
                    .call(find.clone()),
            );
        }
        // Occupy the non-serving peer so that dispatching the first find forces a second pass.
        for _ in 0..2 {
            pending.push(
                peers
                    .ready()
                    .await
                    .expect("fallback has channel capacity")
                    .call(Request::Peers),
            );
        }
        assert_eq!(received_request(&mut handles[0]), Some(block_request(1)));
        assert_eq!(received_request(&mut handles[0]), Some(block_request(9)));
        let client = std::sync::Arc::new(tokio::sync::Mutex::new(handles.remove(0)));
        let received = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let mut buffered = tower::buffer::Buffer::new(
            DrainBetweenPolls {
                inner: peers,
                client: client.clone(),
                received: received.clone(),
            },
            3,
        );
        let ordinary_request = block_request(4);
        let ordinary = buffered
            .ready()
            .await
            .expect("buffer accepts ordinary work")
            .call(ordinary_request.clone());
        timeout(Duration::from_secs(1), async {
            loop {
                // The wake callback injects capacity between readiness passes, but is not a
                // request observer: AtomicWaker consumes its registration on the first wake.
                // Independently drain the real client, as a connection task would.
                let complete = {
                    let mut client = client
                        .try_lock()
                        .expect("test client is not locked across awaits");
                    let mut received = received
                        .try_lock()
                        .expect("test request log is not locked across awaits");
                    while let Some(request) = client.take_request() {
                        received.push(request);
                    }
                    for (actual, expected) in received.iter().zip([&find, &find, &ordinary_request])
                    {
                        assert_eq!(
                            actual.request(),
                            expected,
                            "the buffer's held ordinary request must follow both queued finds"
                        );
                    }
                    received.len() == 3
                };
                if complete {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("queued finds and held ordinary work must dispatch without other traffic");
        // Cancel callers before dropping the real response senders retained in the log.
        drop((pending, ordinary));
    });
}

/// When a network upgrade raises `MinimumPeerVersion` (as at NU8 activation), `PeerSet` dropping
/// outdated `Client`s must immediately transition those peers out of `PeerAddrState::Responded`
/// in `AddressBook` so `recently_live_peers` only reports still-eligible peers.
#[test]
fn upgrade_cutover_immediately_removes_disconnected_peers_from_recently_live_peers() {
    use chrono::Utc;

    use crate::{
        address_book::AddressBook,
        address_book_peers::AddressBookPeers,
        address_book_updater::{AddressBookRequest, AddressBookUpdater, MIN_CHANNEL_SIZE},
        peer::ConnectedAddr,
        types::MetaAddr,
        PeerAddrState,
    };

    let (runtime, _init_guard) = zebra_test::init_async();
    let _guard = runtime.enter();

    let network = Network::new_default_testnet();
    let nu8_activation = NetworkUpgrade::Nu8
        .activation_height(&network)
        .expect("public Testnet schedules NU8");
    let pre_nu8_version =
        Version::min_remote_for_height(&network, nu8_activation.previous().unwrap());
    let nu8_version = Version::min_remote_for_height(&network, nu8_activation);
    assert!(pre_nu8_version < nu8_version);

    let obsolete_addr: PeerSocketAddr = "198.51.100.20:18233".parse().unwrap();
    let eligible_addr: PeerSocketAddr = "198.51.100.21:18233".parse().unwrap();

    let mut book = AddressBook::new(
        "0.0.0.0:0".parse().unwrap(),
        &network,
        DEFAULT_MAX_CONNS_PER_IP,
        tracing::Span::none(),
    );
    book.update(MetaAddr::new_connected(
        obsolete_addr,
        &PeerServices::NODE_NETWORK,
        false,
        "/pre-nu8/".to_string(),
        pre_nu8_version,
    ));
    book.update(MetaAddr::new_connected(
        eligible_addr,
        &PeerServices::NODE_NETWORK,
        false,
        "/nu8/".to_string(),
        nu8_version,
    ));

    let (shared_book, _bans_rx, updater_tx, address_book_service, _metrics_rx, _updater_guard) =
        AddressBookUpdater::spawn_with_address_book(book, MIN_CHANNEL_SIZE);

    let (obsolete_client, mut obsolete_handle) = ClientTestHarness::build()
        .with_version(pre_nu8_version)
        .with_connected_addr(ConnectedAddr::new_outbound_direct(obsolete_addr))
        .with_address_book_updater(updater_tx.clone())
        .finish();
    let (eligible_client, mut eligible_handle) = ClientTestHarness::build()
        .with_version(nu8_version)
        .with_connected_addr(ConnectedAddr::new_outbound_direct(eligible_addr))
        .with_address_book_updater(updater_tx)
        .finish();

    let discovery = stream::iter([
        Ok::<_, BoxError>(Change::Insert(obsolete_addr, obsolete_client.into())),
        Ok(Change::Insert(eligible_addr, eligible_client.into())),
    ])
    .chain(stream::pending());

    let (minimum, best_tip) = MinimumPeerVersion::with_mock_chain_tip(&network);
    best_tip.send_best_tip_height(nu8_activation.previous().unwrap());
    let (mut peers, _peer_guard) = PeerSetBuilder::new()
        .with_discover(discovery)
        .with_minimum_peer_version(minimum)
        .build();

    runtime.block_on(async {
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(matches!(peers.poll_ready(&mut cx), Poll::Ready(Ok(()))));
        assert!(obsolete_handle.wants_connection_heartbeats());
        assert!(eligible_handle.wants_connection_heartbeats());
        assert_eq!(shared_book.recently_live_peers(Utc::now()).len(), 2);

        // Activate NU8: `PeerSet::poll_ready` drops `obsolete_client`, whose `Client::shutdown`
        // enqueues `MetaAddr::new_shutdown(obsolete_addr)` before aborting its heartbeat task.
        best_tip.send_best_tip_height(nu8_activation);
        assert!(matches!(peers.poll_ready(&mut cx), Poll::Ready(Ok(()))));
        assert!(!obsolete_handle.wants_connection_heartbeats());
        assert!(eligible_handle.wants_connection_heartbeats());

        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        let _ = address_book_service
            .oneshot(AddressBookRequest::ReadyPeerCount)
            .await
            .expect("updater is running");

        assert_eq!(
            shared_book
                .lock()
                .unwrap()
                .get(obsolete_addr)
                .map(|entry| entry.last_connection_state()),
            Some(PeerAddrState::Failed),
        );
        let live: Vec<_> = shared_book
            .recently_live_peers(Utc::now())
            .into_iter()
            .map(|entry| entry.addr())
            .collect();
        assert_eq!(live, vec![eligible_addr]);
    });
}
