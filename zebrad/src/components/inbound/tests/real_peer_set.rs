//! Inbound service tests with a real peer set.

#![allow(clippy::unwrap_in_result)]

use std::{iter, net::SocketAddr, time::Duration};

use futures::FutureExt;
use indexmap::IndexSet;
use tokio::{
    io::AsyncReadExt,
    net::{TcpListener, TcpSocket},
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};
use tower::{
    buffer::Buffer, builder::ServiceBuilder, load_shed::LoadShed, util::BoxService, ServiceExt,
};

use zebra_chain::{
    block::{self, Height},
    parameters::{Network, ShieldedPoolFreezes},
    serialization::ZcashDeserializeInto,
    transaction::{AuthDigest, Hash as TxHash, Transaction, UnminedTx, UnminedTxId, WtxId},
};
use zebra_consensus::{error::TransactionError, router::RouterError, transaction};
use zebra_network::{
    canonical_peer_addr, connect_isolated_tcp_direct_with_inbound, types::InventoryHash, CacheDir,
    Config as NetworkConfig, InventoryResponse, PeerError, Request, Response, SharedPeerError,
};
use zebra_node_services::mempool;
use zebra_rpc::SubmitBlockChannel;
use zebra_state::Config as StateConfig;
use zebra_test::mock_service::{MockService, PanicAssertion};

use crate::{
    components::{
        inbound::{downloads::MAX_INBOUND_CONCURRENCY, Inbound, InboundSetupData},
        mempool::{gossip_mempool_transaction_id, Config as MempoolConfig, Mempool},
        sync::{self, BlockGossipError, SyncStatus},
    },
    BoxError,
};

use InventoryResponse::*;

/// Check that a network stack with an empty address book only contains the local listener port,
/// by querying the inbound service via a local TCP connection.
///
/// Uses a real Zebra network stack with a local listener address,
/// and an isolated Zebra inbound TCP connection.
#[tokio::test]
async fn inbound_peers_empty_address_book() -> Result<(), crate::BoxError> {
    let (
        // real services
        connected_peer_service,
        inbound_service,
        _peer_set,
        _mempool_service,
        _state_service,
        // mocked services
        _mock_block_verifier,
        _mock_tx_verifier,
        // real tasks
        block_gossip_task_handle,
        tx_gossip_task_handle,
        // real open socket addresses
        listen_addr,
    ) = setup(None).await;

    // yield and sleep until the address book lock is released.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // Send a request to inbound directly
    let request = inbound_service.clone().oneshot(Request::Peers);
    let response = request.await;
    match response.as_ref() {
        Ok(Response::Peers(single_peer)) if single_peer.len() == 1 => {
            assert_eq!(
                single_peer.first().unwrap().addr(),
                canonical_peer_addr(listen_addr)
            )
        }
        Ok(Response::Peers(_peer_list)) => unreachable!(
            "`Peers` response should contain a single peer, \
             actual result: {:?}",
            response
        ),
        _ => unreachable!(
            "`Peers` requests should always respond `Ok(Response::Peers(_))`, \
             actual result: {:?}",
            response
        ),
    };

    // Send a request via the connected peer, via a local TCP connection, to the inbound service
    let request = connected_peer_service.clone().oneshot(Request::Peers);
    let response = request.await;
    match response.as_ref() {
        Ok(Response::Peers(single_peer)) if single_peer.len() == 1 => {
            assert_eq!(
                single_peer.first().unwrap().addr(),
                canonical_peer_addr(listen_addr)
            )
        }
        Ok(Response::Peers(_peer_list)) => unreachable!(
            "`Peers` response should contain a single peer, \
             actual result: {:?}",
            response
        ),
        _ => unreachable!(
            "`Peers` requests should always respond `Ok(Response::Peers(_))`, \
             actual result: {:?}",
            response
        ),
    };

    let block_gossip_result = block_gossip_task_handle.now_or_never();
    assert!(
        block_gossip_result.is_none(),
        "unexpected error or panic in block gossip task: {block_gossip_result:?}",
    );

    let tx_gossip_result = tx_gossip_task_handle.now_or_never();
    assert!(
        tx_gossip_result.is_none(),
        "unexpected error or panic in transaction gossip task: {tx_gossip_result:?}",
    );

    Ok(())
}

/// Check that a network stack with an empty state responds to block requests with `notfound`.
///
/// Uses a real Zebra network stack, with an isolated Zebra inbound TCP connection.
#[tokio::test(flavor = "multi_thread")]
async fn inbound_block_empty_state_notfound() -> Result<(), crate::BoxError> {
    let (
        // real services
        connected_peer_service,
        inbound_service,
        _peer_set,
        _mempool_service,
        _state_service,
        // mocked services
        _mock_block_verifier,
        _mock_tx_verifier,
        // real tasks
        block_gossip_task_handle,
        tx_gossip_task_handle,
        // real open socket addresses
        _listen_addr,
    ) = setup(None).await;

    let test_block = block::Hash([0x11; 32]);

    // Send a request to inbound directly
    let request = inbound_service
        .clone()
        .oneshot(Request::BlocksByHash(iter::once(test_block).collect()));
    let response = request.await;
    match response.as_ref() {
        Ok(Response::Blocks(single_block)) if single_block.len() == 1 => {
            assert_eq!(single_block.first().unwrap(), &Missing(test_block));
        }
        Ok(Response::Blocks(_block_list)) => unreachable!(
            "`BlocksByHash` response should contain a single block, \
             actual result: {:?}",
            response
        ),
        _ => unreachable!(
            "inbound service should respond to `BlocksByHash` with `Ok(Response::Blocks(_))`, \
             actual result: {:?}",
            response
        ),
    };

    // Outbound downloads use getdata on the wire, decoded as BlocksByHash by the inbound service.
    let response = timeout(
        2 * zebra_network::constants::REQUEST_TIMEOUT,
        connected_peer_service
            .clone()
            .oneshot(Request::BlockDownload {
                hash: test_block,
                advertiser: None,
            }),
    )
    .await
    .expect("wire download readiness and response must remain bounded");
    if let Err(missing_error) = response.as_ref() {
        let missing_error = missing_error
            .downcast_ref::<SharedPeerError>()
            .expect("unexpected inner error type, expected SharedPeerError");

        // Unfortunately, we can't access SharedPeerError's inner type,
        // so we can't compare the actual responses.
        let expected = PeerError::NotFoundResponse(vec![InventoryHash::Block(test_block)]);
        let expected = SharedPeerError::from(expected);
        assert_eq!(missing_error.inner_debug(), expected.inner_debug());
    } else {
        unreachable!(
            "peer::Connection should map missing `BlockDownload` responses as `Err(SharedPeerError(NotFoundResponse(_)))`, \
             actual result: {:?}",
            response
        )
    };

    let block_gossip_result = block_gossip_task_handle.now_or_never();
    assert!(
        block_gossip_result.is_none(),
        "unexpected error or panic in block gossip task: {block_gossip_result:?}",
    );

    let tx_gossip_result = tx_gossip_task_handle.now_or_never();
    assert!(
        tx_gossip_result.is_none(),
        "unexpected error or panic in transaction gossip task: {tx_gossip_result:?}",
    );

    Ok(())
}

/// Check that a network stack with an empty state responds to single transaction requests with `notfound`.
///
/// Uses a real Zebra network stack, with an isolated Zebra inbound TCP connection.
#[tokio::test]
async fn inbound_tx_empty_state_notfound() -> Result<(), crate::BoxError> {
    let (
        // real services
        connected_peer_service,
        inbound_service,
        _peer_set,
        _mempool_service,
        _state_service,
        // mocked services
        _mock_block_verifier,
        _mock_tx_verifier,
        // real tasks
        block_gossip_task_handle,
        tx_gossip_task_handle,
        // real open socket addresses
        _listen_addr,
    ) = setup(None).await;

    let test_tx = UnminedTxId::from_legacy_id(TxHash([0x22; 32]));
    let test_wtx: UnminedTxId = WtxId {
        id: TxHash([0x33; 32]),
        auth_digest: AuthDigest([0x44; 32]),
    }
    .into();

    // Test both transaction ID variants, separately and together
    for txs in [vec![test_tx], vec![test_wtx], vec![test_tx, test_wtx]] {
        // Send a request to inbound directly
        let request = inbound_service
            .clone()
            .oneshot(Request::TransactionsById(txs.iter().copied().collect()));
        let response = request.await;
        match response.as_ref() {
            Ok(Response::Transactions(response_txs)) => {
                // The response order is unstable, because it depends on concurrent inbound futures.
                // In #2244 we will fix this by replacing response Vecs with HashSets.
                for tx in &txs {
                    assert!(
                        response_txs.contains(&Missing(*tx)),
                        "expected {tx:?}, but it was not in the response"
                    );
                }
                assert_eq!(response_txs.len(), txs.len());
            }
            _ => unreachable!(
                "inbound service should respond to `TransactionsById` with `Ok(Response::Transactions(_))`, \
                 actual result: {:?}",
                response
            ),
        };

        // Send a request via the connected peer, via a local TCP connection, to the inbound service
        let response = connected_peer_service
            .clone()
            .oneshot(Request::TransactionsById(txs.iter().copied().collect()))
            .await;
        if let Err(missing_error) = response.as_ref() {
            let missing_error = missing_error
                .downcast_ref::<SharedPeerError>()
                .expect("unexpected inner error type, expected SharedPeerError");

            // Unfortunately, we can't access SharedPeerError's inner type,
            // so we can't compare the actual responses.
            if txs.len() <= 1 {
                let expected = PeerError::NotFoundResponse(
                    txs.iter().copied().map(InventoryHash::from).collect(),
                );
                let expected = SharedPeerError::from(expected);
                assert_eq!(missing_error.inner_debug(), expected.inner_debug());
            } else {
                // The response order is unstable, because it depends on concurrent inbound futures.
                // In #2244 we will fix this by replacing response Vecs with HashSets.
                //
                // Assume there are only 2 transactions.
                let expected1: Vec<InventoryHash> =
                    txs.iter().copied().map(InventoryHash::from).collect();
                let expected2: Vec<InventoryHash> =
                    txs.iter().rev().copied().map(InventoryHash::from).collect();

                let expected: Vec<String> = [expected1, expected2]
                    .into_iter()
                    .map(PeerError::NotFoundResponse)
                    .map(|error| SharedPeerError::from(error).inner_debug())
                    .collect();
                let actual = missing_error.inner_debug();

                assert!(
                    expected.iter().any(|expected| expected == &actual),
                    "unexpected response: {actual:?} \
                     expected one of: {expected:?}",
                );
            }
        } else {
            unreachable!(
                "peer::Connection should map missing `TransactionsById` responses as `Err(SharedPeerError(NotFoundResponse(_)))`, \
                 actual result: {:?}",
                response
            )
        };
    }

    let block_gossip_result = block_gossip_task_handle.now_or_never();
    assert!(
        block_gossip_result.is_none(),
        "unexpected error or panic in block gossip task: {block_gossip_result:?}",
    );

    let tx_gossip_result = tx_gossip_task_handle.now_or_never();
    assert!(
        tx_gossip_result.is_none(),
        "unexpected error or panic in transaction gossip task: {tx_gossip_result:?}",
    );

    Ok(())
}

/// Check that a network stack:
/// - returns a `NotFound` error after an unrelated transaction followed by explicit missing IDs, and
/// - returns a `NotFoundRegistry` error for repeated requests for those missing IDs.
///
/// The requests are coming from the full stack to the isolated peer,
/// so this is the reverse of the previous tests.
///
/// Uses a Zebra network stack's peer set to query an isolated Zebra TCP connection,
/// with an unrelated transaction test responder.
#[tokio::test(flavor = "multi_thread")]
async fn outbound_tx_unrelated_response_notfound() -> Result<(), crate::BoxError> {
    // Send an unrelated transaction before explicitly reporting the requested IDs as missing.
    let unrelated_response: Transaction =
        zebra_test::vectors::DUMMY_TX1.zcash_deserialize_into()?;
    let unrelated_response = Response::Transactions(vec![Available((
        std::sync::Arc::new(unrelated_response).into(),
        None,
    ))]);

    let (
        // real services
        _connected_peer_service,
        _inbound_service,
        peer_set,
        _mempool_service,
        _state_service,
        // mocked services
        _mock_block_verifier,
        _mock_tx_verifier,
        // real tasks
        block_gossip_task_handle,
        tx_gossip_task_handle,
        // real open socket addresses
        _listen_addr,
    ) = setup(Some(unrelated_response)).await;

    let test_tx5 = UnminedTxId::from_legacy_id(TxHash([0x55; 32]));
    let test_wtx67: UnminedTxId = WtxId {
        id: TxHash([0x66; 32]),
        auth_digest: AuthDigest([0x77; 32]),
    }
    .into();
    let test_tx8 = UnminedTxId::from_legacy_id(TxHash([0x88; 32]));
    let test_wtx91: UnminedTxId = WtxId {
        id: TxHash([0x99; 32]),
        auth_digest: AuthDigest([0x11; 32]),
    }
    .into();

    // Test both transaction ID variants, separately and together.
    // These IDs all need to be different, to avoid polluting the inventory registry between tests.
    for txs in [vec![test_tx5], vec![test_wtx67], vec![test_tx8, test_wtx91]] {
        // Send a request via the peer set, via a local TCP connection,
        // to the isolated peer's `unrelated_response` inbound service
        let response = peer_set
            .clone()
            .oneshot(Request::TransactionsById(txs.iter().copied().collect()))
            .await;

        // Unfortunately, we can't access SharedPeerError's inner type,
        // so we can't compare the actual responses.
        if let Err(missing_error) = response.as_ref() {
            let missing_error = missing_error
                .downcast_ref::<SharedPeerError>()
                .expect("unexpected inner error type, expected SharedPeerError");

            if txs.len() <= 1 {
                let expected = PeerError::NotFoundResponse(
                    txs.iter().copied().map(InventoryHash::from).collect(),
                );
                let expected = SharedPeerError::from(expected);
                assert_eq!(missing_error.inner_debug(), expected.inner_debug());
            } else {
                // The response order is unstable, because it depends on concurrent inbound futures.
                // In #2244 we will fix this by replacing response Vecs with HashSets.
                //
                // Assume there are only 2 transactions.
                let expected1: Vec<InventoryHash> =
                    txs.iter().copied().map(InventoryHash::from).collect();
                let expected2: Vec<InventoryHash> =
                    txs.iter().rev().copied().map(InventoryHash::from).collect();

                let expected: Vec<String> = [expected1, expected2]
                    .into_iter()
                    .map(PeerError::NotFoundResponse)
                    .map(|error| SharedPeerError::from(error).inner_debug())
                    .collect();
                let actual = missing_error.inner_debug();

                assert!(
                    expected.iter().any(|expected| expected == &actual),
                    "unexpected response: {actual:?} \
                     expected one of: {expected:?}",
                );
            }
        } else {
            unreachable!(
                "peer::Connection should map missing `TransactionsById` responses as `Err(SharedPeerError(NotFoundResponse(_)))`, \
                 actual result: {:?}",
                response
            )
        };

        // The peer set only does routing for single-transaction requests.
        // (But the inventory tracker tracks the response to requests of any size.)
        for tx in &txs {
            // Now send the same request to the  peer set,
            // but expect a local failure from the inventory registry.
            let response = peer_set
                .clone()
                .oneshot(Request::TransactionsById(iter::once(tx).copied().collect()))
                .await;

            // The only ready peer explicitly reported this ID as missing, so the registry
            // must reject the repeated request without another network round trip.
            if let Err(missing_error) = response.as_ref() {
                let missing_error = missing_error
                    .downcast_ref::<SharedPeerError>()
                    .expect("unexpected inner error type, expected SharedPeerError");

                // Unfortunately, we can't access SharedPeerError's inner type,
                // so we can't compare the actual responses.
                let expected = PeerError::NotFoundRegistry(vec![InventoryHash::from(*tx)]);
                let expected = SharedPeerError::from(expected);
                assert_eq!(missing_error.inner_debug(), expected.inner_debug());
            } else {
                unreachable!(
                    "peer::Connection should map missing `TransactionsById` responses as `Err(SharedPeerError(NotFoundRegistry(_)))`, \
                     actual result: {:?}",
                    response
                )
            };
        }
    }

    let block_gossip_result = block_gossip_task_handle.now_or_never();
    assert!(
        block_gossip_result.is_none(),
        "unexpected error or panic in block gossip task: {block_gossip_result:?}",
    );

    let tx_gossip_result = tx_gossip_task_handle.now_or_never();
    assert!(
        tx_gossip_result.is_none(),
        "unexpected error or panic in transaction gossip task: {tx_gossip_result:?}",
    );

    Ok(())
}

/// Check that a network stack:
/// - returns a partial notfound response, when a peer partially responds to a multi-transaction request,
/// - returns a `NotFoundRegistry` error for repeated requests for explicitly missing IDs.
///
/// The requests are coming from the full stack to the isolated peer.
#[tokio::test(flavor = "multi_thread")]
async fn outbound_tx_partial_response_notfound() -> Result<(), crate::BoxError> {
    // Send a duplicate transaction before explicitly reporting the remaining IDs as missing.
    let repeated_tx: Transaction = zebra_test::vectors::DUMMY_TX1.zcash_deserialize_into()?;
    let repeated_tx: UnminedTx = std::sync::Arc::new(repeated_tx).into();
    let repeated_response = Response::Transactions(vec![
        Available((repeated_tx.clone(), None)),
        Available((repeated_tx.clone(), None)),
    ]);

    let (
        // real services
        _connected_peer_service,
        _inbound_service,
        peer_set,
        _mempool_service,
        _state_service,
        // mocked services
        _mock_block_verifier,
        _mock_tx_verifier,
        // real tasks
        block_gossip_task_handle,
        tx_gossip_task_handle,
        // real open socket addresses
        _listen_addr,
    ) = setup(Some(repeated_response)).await;

    let missing_tx_id = UnminedTxId::from_legacy_id(TxHash([0x22; 32]));

    let txs = [missing_tx_id, repeated_tx.id];

    // Send a request via the peer set, via a local TCP connection,
    // to the isolated peer's `repeated_response` inbound service
    let response = peer_set
        .clone()
        .oneshot(Request::TransactionsById(txs.iter().copied().collect()))
        .await;

    if let Ok(Response::Transactions(tx_response)) = response.as_ref() {
        let available: Vec<UnminedTx> = tx_response
            .iter()
            .filter_map(InventoryResponse::available)
            .map(|(tx, _)| tx)
            .collect();
        let missing: Vec<UnminedTxId> = tx_response
            .iter()
            .filter_map(InventoryResponse::missing)
            .collect();

        assert_eq!(available, vec![repeated_tx]);
        assert_eq!(missing, vec![missing_tx_id]);
    } else {
        unreachable!(
            "peer::Connection should map partial `TransactionsById` responses as `Ok(Response::Transactions(_))`, \
             actual result: {:?}",
            response
        )
    };

    // Now send another request to the peer set with only the missing transaction,
    // but expect a local failure from the inventory registry.
    //
    // The peer set only does routing for single-transaction requests.
    // (But the inventory tracker tracks the response to requests of any size.)
    let response = peer_set
        .clone()
        .oneshot(Request::TransactionsById(
            iter::once(missing_tx_id).collect(),
        ))
        .await;

    // The only ready peer in the PeerSet failed the same request,
    // so we expect the peer set to return a `NotFoundRegistry` error immediately.
    //
    // If these asserts fail, then the PeerSet isn't returning inv routing error responses.
    // (Or the missing inventory from the previous timeout wasn't registered correctly.)
    if let Err(missing_error) = response.as_ref() {
        let missing_error = missing_error
            .downcast_ref::<SharedPeerError>()
            .expect("unexpected inner error type, expected SharedPeerError");

        // Unfortunately, we can't access SharedPeerError's inner type,
        // so we can't compare the actual responses.
        let expected = PeerError::NotFoundRegistry(vec![InventoryHash::from(missing_tx_id)]);
        let expected = SharedPeerError::from(expected);
        assert_eq!(missing_error.inner_debug(), expected.inner_debug());
    } else {
        unreachable!(
            "peer::Connection should map missing `TransactionsById` responses as `Err(SharedPeerError(NotFoundRegistry(_)))`, \
             actual result: {:?}",
            response
        )
    };

    let block_gossip_result = block_gossip_task_handle.now_or_never();
    assert!(
        block_gossip_result.is_none(),
        "unexpected error or panic in block gossip task: {block_gossip_result:?}",
    );

    let tx_gossip_result = tx_gossip_task_handle.now_or_never();
    assert!(
        tx_gossip_result.is_none(),
        "unexpected error or panic in transaction gossip task: {tx_gossip_result:?}",
    );

    Ok(())
}

/// The real inbound and mempool services must not keep their own network running.
#[tokio::test]
async fn dropping_network_owner_stops_real_inbound_consumers() {
    let _init_guard = zebra_test::init();
    let (
        connected_peer,
        inbound,
        network,
        mempool,
        _state,
        _block_verifier,
        _tx_verifier,
        block_gossip,
        tx_gossip,
        listen_addr,
    ) = timeout(
        Duration::from_secs(30),
        setup(Some(Response::Peers(Vec::new()))),
    )
    .await
    .expect("the real local network fixture must initialize");
    let shutdown_bound = Duration::from_secs(5);

    // These fixture tasks are independent external owners, unlike Inbound and Mempool.
    block_gossip.abort();
    tx_gossip.abort();
    timeout(shutdown_bound, async {
        let _ = tokio::join!(block_gossip, tx_gossip);
    })
    .await
    .expect("the independent gossip owners must stop");

    let last_owner = network.clone();
    drop(network);
    timeout(shutdown_bound, last_owner.clone().oneshot(Request::Peers))
        .await
        .expect("dropping one owning clone must preserve request routing")
        .expect("the connected peer must still respond");
    timeout(
        shutdown_bound,
        connected_peer.clone().oneshot(Request::Peers),
    )
    .await
    .expect("the real inbound handler must answer requests")
    .expect("the inbound and mempool setup must remain healthy");

    // Receiving the local Version proves this second connection is inside a real pending
    // handshake, rather than merely sitting in the listener's accept queue.
    // Use a distinct source IP: the connected peer already occupies the default per-IP limit.
    let pending_socket = TcpSocket::new_v4().unwrap();
    pending_socket.bind("127.0.0.2:0".parse().unwrap()).unwrap();
    let mut pending_handshake = timeout(shutdown_bound, pending_socket.connect(listen_addr))
        .await
        .unwrap()
        .unwrap();
    timeout(shutdown_bound, pending_handshake.read_exact(&mut [0; 1]))
        .await
        .expect("the listener must start the pending handshake")
        .unwrap();
    let background = last_owner.background_service();
    drop(last_owner);

    timeout(shutdown_bound, async {
        let listener_closed = async {
            loop {
                match TcpListener::bind(listen_addr).await {
                    Ok(listener) => break listener,
                    Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(error) => panic!("unexpected listener rebind failure: {error}"),
                }
            }
        };
        let peer_closed = async {
            while connected_peer.clone().oneshot(Request::Peers).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let pending_closed = async {
            tokio::io::copy(&mut pending_handshake, &mut tokio::io::sink())
                .await
                .expect("aborting a pending handshake must close its TCP stream");
        };
        let (_listener, (), ()) = tokio::join!(listener_closed, peer_closed, pending_closed);
        assert!(background.oneshot(Request::Peers).await.is_err());
    })
    .await
    .expect("listener, connected client, and pending handshake must stop with the runtime alive");

    // Keep the real consumer services alive through the shutdown assertion.
    drop((inbound, mempool));
}

/// Setup a real Zebra network stack, with a connected peer using a real isolated network stack.
///
/// The isolated peer responds to every request with `isolated_peer_response`, adding explicit
/// missing IDs for requested transactions absent from that response.
/// If no response is provided, the isolated peer ignores inbound requests.
///
/// Uses fake verifiers, and does not run a block syncer task.
async fn setup(
    isolated_peer_response: Option<Response>,
) -> (
    // real services
    // connected peer which responds with isolated_peer_response
    Buffer<zebra_network::Client, zebra_network::Request>,
    // inbound service
    LoadShed<
        Buffer<
            BoxService<zebra_network::Request, zebra_network::Response, BoxError>,
            zebra_network::Request,
        >,
    >,
    // outbound peer set (only has the connected peer)
    zebra_network::NetworkService,
    Buffer<BoxService<mempool::Request, mempool::Response, BoxError>, mempool::Request>,
    Buffer<BoxService<zebra_state::Request, zebra_state::Response, BoxError>, zebra_state::Request>,
    // mocked services
    MockService<zebra_consensus::Request, block::Hash, PanicAssertion, RouterError>,
    MockService<
        transaction::MempoolRequest,
        transaction::MempoolResponse,
        PanicAssertion,
        TransactionError,
    >,
    // real tasks
    JoinHandle<Result<(), BlockGossipError>>,
    JoinHandle<Result<(), BoxError>>,
    // real open socket addresses
    SocketAddr,
) {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    // Open a listener on an unused IPv4 localhost port
    let config_listen_addr = "127.0.0.1:0".parse().unwrap();

    // Inbound
    let (setup_tx, setup_rx) = oneshot::channel();
    let inbound_service = Inbound::new(MAX_INBOUND_CONCURRENCY, setup_rx);
    // TODO: add a timeout just above the service, if needed
    let inbound_service = ServiceBuilder::new()
        .load_shed()
        .buffer(10)
        .service(BoxService::new(inbound_service));

    // State
    // UTXO verification doesn't matter for these tests.
    let state_config = StateConfig::ephemeral();
    let (state_service, _read_only_state_service, latest_chain_tip, chain_tip_change) =
        zebra_state::init(
            state_config,
            &network,
            Height::MAX,
            ShieldedPoolFreezes::builtin(&network),
            0,
        )
        .await;
    let state_service = ServiceBuilder::new().buffer(10).service(state_service);

    // Network
    let network_config = NetworkConfig {
        network: network.clone(),
        listen_addr: config_listen_addr,

        // Stop Zebra making outbound connections
        initial_mainnet_peers: IndexSet::new(),
        initial_testnet_peers: IndexSet::new(),
        cache_dir: CacheDir::disabled(),

        ..NetworkConfig::default()
    };
    let (mut peer_set, address_book, _, block_advertiser, _) = zebra_network::init(
        network_config,
        inbound_service.clone(),
        latest_chain_tip.clone(),
        "Zebra user agent".to_string(),
    )
    .await;

    // Inbound listener
    let listen_addr = address_book.lock().unwrap().local_listener_socket_addr();

    assert_ne!(
        listen_addr.port(),
        0,
        "dynamic ports are replaced with OS-assigned ports"
    );
    assert_eq!(
        listen_addr.ip(),
        config_listen_addr.ip(),
        "IP addresses are correctly propagated"
    );

    // Fake syncer
    let (sync_status, mut recent_syncs) = SyncStatus::new();

    // Fake verifiers
    let mock_block_verifier = MockService::build().for_unit_tests();
    let buffered_block_verifier = ServiceBuilder::new()
        .buffer(10)
        .service(BoxService::new(mock_block_verifier.clone()));
    let mock_tx_verifier = MockService::build().for_unit_tests();
    let buffered_tx_verifier = ServiceBuilder::new()
        .buffer(10)
        .service(BoxService::new(mock_tx_verifier.clone()));

    // Mempool
    let (misbehavior_tx, _misbehavior_rx) = tokio::sync::mpsc::channel(1);
    let mempool_config = MempoolConfig::default();
    let (mut mempool_service, transaction_subscriber, _transaction_verified) = Mempool::new(
        &network,
        &mempool_config,
        peer_set.background_service(),
        state_service.clone(),
        buffered_tx_verifier.clone(),
        sync_status.clone(),
        latest_chain_tip.clone(),
        chain_tip_change.clone(),
        misbehavior_tx,
    );
    mempool_service.skip_tip_age_check();

    // Enable the mempool
    mempool_service.enable(&mut recent_syncs).await;
    let mempool_service = ServiceBuilder::new()
        .buffer(10)
        .boxed()
        // boxed() needs this extra tiny buffer
        .buffer(1)
        .service(mempool_service);

    // Initialize the inbound service
    let (misbehavior_sender, _misbehavior_rx) = tokio::sync::mpsc::channel(1);
    let setup_data = InboundSetupData {
        address_book,
        block_download_peer_set: peer_set.background_service(),
        block_verifier: buffered_block_verifier,
        mempool: mempool_service.clone(),
        state: state_service.clone(),
        latest_chain_tip,
        misbehavior_sender,
    };
    let r = setup_tx.send(setup_data);
    // We can't expect or unwrap because the returned Result does not implement Debug
    assert!(r.is_ok(), "unexpected setup channel send failure");

    let submitblock_channel = SubmitBlockChannel::new();

    let block_gossip_task_handle = tokio::spawn(sync::gossip_best_tip_block_hashes(
        sync_status.clone(),
        chain_tip_change,
        block_advertiser,
        Some(submitblock_channel.receiver()),
    ));

    let tx_gossip_task_handle = tokio::spawn(gossip_mempool_transaction_id(
        transaction_subscriber.subscribe(),
        peer_set.clone(),
    ));

    // Set up the inbound service response for the isolated peer
    let isolated_peer_response = isolated_peer_response.unwrap_or(Response::Nil);
    let response_inbound_service = tower::service_fn(move |req| {
        let mut isolated_peer_response = isolated_peer_response.clone();
        if let (Request::TransactionsById(ids), Response::Transactions(transactions)) =
            (req, &mut isolated_peer_response)
        {
            for id in ids {
                if !transactions.iter().any(|transaction| match transaction {
                    Available((tx, _)) => tx.id == id,
                    Missing(missing_id) => *missing_id == id,
                }) {
                    transactions.push(Missing(id));
                }
            }
        }
        async move { Ok::<Response, BoxError>(isolated_peer_response) }
    });
    let user_agent = "test".to_string();

    // Open a fake peer connection to the inbound listener, using the isolated connection API
    let connected_peer_service = connect_isolated_tcp_direct_with_inbound(
        &network,
        listen_addr,
        user_agent,
        response_inbound_service,
    )
    .await
    .expect("local listener connection succeeds");
    let connected_peer_service = ServiceBuilder::new()
        .buffer(10)
        .service(connected_peer_service);

    // Make the peer set find the new peer
    let _ = peer_set
        .ready()
        .await
        .expect("peer set becomes ready without errors");

    // there is no syncer task, and the verifiers are fake,
    // but the network stack is all real
    (
        // real services
        connected_peer_service,
        inbound_service,
        peer_set,
        mempool_service,
        state_service,
        // mocked services
        mock_block_verifier,
        mock_tx_verifier,
        // real tasks
        block_gossip_task_handle,
        tx_gossip_task_handle,
        // real open socket addresses
        listen_addr,
    )
}

mod submitblock_test {
    use std::io;
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;
    use tracing::{Instrument, Level};
    use tracing_subscriber::fmt;
    use zebra_rpc::SubmitBlockChannel;

    use super::*;

    // Custom in-memory writer to capture logs
    struct TestWriter(Arc<Mutex<Vec<u8>>>, Arc<Notify>);

    impl io::Write for TestWriter {
        #[allow(clippy::unwrap_in_result)]
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut logs = self.0.lock().unwrap();
            logs.extend_from_slice(buf);
            self.1.notify_one();
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn submitblock_channel() -> Result<(), crate::BoxError> {
        let logs = Arc::new(Mutex::new(Vec::new()));
        let log_written = Arc::new(Notify::new());
        let writer_notify = log_written.clone();
        let log_sink = logs.clone();

        // Set up a tracing subscriber with a custom writer
        let subscriber = fmt()
            .with_max_level(Level::INFO)
            .with_writer(move || TestWriter(log_sink.clone(), writer_notify.clone()))
            .finish();

        let _guard = tracing::subscriber::set_default(subscriber);

        let (sync_status, _recent_syncs) = SyncStatus::new();

        // State
        let state_config = StateConfig::ephemeral();
        let (_state_service, _read_only_state_service, latest_chain_tip, chain_tip_change) =
            zebra_state::init(
                state_config,
                &Network::Mainnet,
                Height::MAX,
                ShieldedPoolFreezes::builtin(&Network::Mainnet),
                0,
            )
            .await;

        let config_listen_addr = "127.0.0.1:0".parse().unwrap();

        // Network
        let network_config = NetworkConfig {
            network: Network::Mainnet,
            listen_addr: config_listen_addr,

            // Stop Zebra making outbound connections
            initial_mainnet_peers: IndexSet::new(),
            initial_testnet_peers: IndexSet::new(),
            cache_dir: CacheDir::disabled(),

            ..NetworkConfig::default()
        };

        // Inbound
        let (_setup_tx, setup_rx) = oneshot::channel();
        let inbound_service = Inbound::new(MAX_INBOUND_CONCURRENCY, setup_rx);
        let inbound_service = ServiceBuilder::new()
            .load_shed()
            .buffer(10)
            .service(BoxService::new(inbound_service));

        let (_peer_set, _address_book, _misbehavior_tx, block_advertiser, _) = zebra_network::init(
            network_config,
            inbound_service.clone(),
            latest_chain_tip.clone(),
            "Zebra user agent".to_string(),
        )
        .await;

        // Start the block gossip task with a SubmitBlockChannel
        let submitblock_channel = SubmitBlockChannel::new();
        // Send a block to the channel
        submitblock_channel
            .sender()
            .send((block::Hash([1; 32]), block::Height(1)))
            .await
            .unwrap();
        let gossip_task_handle = tokio::spawn(
            sync::gossip_best_tip_block_hashes(
                sync_status.clone(),
                chain_tip_change,
                block_advertiser,
                Some(submitblock_channel.receiver()),
            )
            .in_current_span(),
        );

        // Wait for the gossip task's log instead of the unrelated periodic gossip delay.
        tokio::time::timeout(Duration::from_secs(7), async {
            loop {
                let notified = log_written.notified();
                if String::from_utf8_lossy(&logs.lock().unwrap())
                    .contains("sending mined block broadcast")
                {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("the gossip task must process the submitted block");

        // Check that the block was processed as a mined block by the gossip task.
        let captured_logs = logs.lock().unwrap();
        let log_output = String::from_utf8(captured_logs.clone()).unwrap();

        assert!(log_output.contains("initializing block gossip task"));
        assert!(log_output.contains("sending mined block broadcast"));

        std::mem::drop(gossip_task_handle);

        Ok(())
    }
}
