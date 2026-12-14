//! Fixed test vectors for peer connections.
//!
//! TODO: add tests for:
//!   - inbound message as request
//!   - inbound message, but not a request (or a response)

use std::{
    collections::{HashMap, HashSet},
    sync::{atomic::Ordering, Arc, Mutex},
    task::Poll,
    time::{Duration, Instant},
};

use futures::{
    channel::{mpsc, oneshot},
    sink::SinkMapErr,
    FutureExt, SinkExt, StreamExt,
};
use metrics::{
    atomics::AtomicU64, Counter, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString,
    Unit,
};
use tower::load_shed::error::Overloaded;
use tracing::Span;

use zebra_chain::{
    block::{self, Block},
    serialization::{SerializationError, ZcashDeserializeInto},
    transaction::{self, UnminedTx},
};
use zebra_test::mock_service::{MockService, PanicAssertion};

use crate::{
    constants::{
        GETDATA_MAX_BLOCK_COUNT, MAX_OVERLOAD_DROP_PROBABILITY, MIN_OVERLOAD_DROP_PROBABILITY,
        REQUEST_TIMEOUT,
    },
    peer::{
        connection::{overload_drop_connection_probability, Connection, Handler, State},
        ClientRequest, ErrorSlot,
    },
    protocol::{
        external::{InventoryHash, Message},
        internal::InventoryResponse,
    },
    types::Nonce,
    PeerError, Request, Response,
};

#[derive(Default)]
struct ConnectionMetricsRecorder {
    counters: Mutex<HashMap<Key, Arc<AtomicU64>>>,
    gauges: Mutex<HashMap<String, Arc<AtomicU64>>>,
}

impl ConnectionMetricsRecorder {
    fn counter(&self, key: Key) -> u64 {
        self.counters
            .lock()
            .expect("test recorder mutex is unpoisoned")
            .get(&key)
            .map_or(0, |value| value.load(Ordering::Relaxed))
    }

    fn state(&self, command: &str) -> f64 {
        let gauges = self
            .gauges
            .lock()
            .expect("test recorder mutex is unpoisoned");
        f64::from_bits(
            gauges
                .get(command)
                .expect("the connection recorded this state")
                .load(Ordering::Relaxed),
        )
    }
}

impl Recorder for ConnectionMetricsRecorder {
    fn describe_counter(&self, _key: KeyName, _unit: Option<Unit>, _description: SharedString) {}

    fn describe_gauge(&self, _key: KeyName, _unit: Option<Unit>, _description: SharedString) {}

    fn describe_histogram(&self, _key: KeyName, _unit: Option<Unit>, _description: SharedString) {}

    fn register_counter(&self, key: &Key, _metadata: &Metadata<'_>) -> Counter {
        Counter::from_arc(
            self.counters
                .lock()
                .expect("test recorder mutex is unpoisoned")
                .entry(key.clone())
                .or_default()
                .clone(),
        )
    }

    fn register_gauge(&self, key: &Key, _metadata: &Metadata<'_>) -> Gauge {
        if key.name() != "zebra.net.connection.state" {
            return Gauge::noop();
        }

        let mut labels = key.labels();
        let command = labels.next().expect("connection state has a command label");
        assert_eq!(command.key(), "command");
        assert!(
            labels.next().is_none(),
            "state must not have per-peer labels"
        );
        let mut gauges = self
            .gauges
            .lock()
            .expect("test recorder mutex is unpoisoned");
        Gauge::from_arc(
            gauges
                .entry(command.value().to_owned())
                .or_default()
                .clone(),
        )
    }

    fn register_histogram(&self, _key: &Key, _metadata: &Metadata<'_>) -> Histogram {
        Histogram::noop()
    }
}

/// Aggregate gauges count concurrent peers and return to zero after transitions and disconnects.
#[tokio::test]
async fn connection_state_metrics_return_to_zero() {
    let _init_guard = zebra_test::init();
    let recorder = ConnectionMetricsRecorder::default();
    let mut series_count = None;

    metrics::with_local_recorder(&recorder, || {
        for cycle in 0..8 {
            let (first, mut client_tx, _service, mut outbound_messages, _error_slot) =
                new_test_connection();
            let (second, _idle_client_tx, _idle_service, _idle_messages, _idle_error_slot) =
                new_test_connection();
            let (mut peer_tx, peer_rx) = mpsc::channel(1);
            let (mut idle_peer_tx, idle_peer_rx) = mpsc::channel(1);
            let first = first.run(peer_rx).shared();
            let second = second.run(idle_peer_rx).shared();

            assert_eq!(first.clone().now_or_never(), None);
            assert_eq!(second.clone().now_or_never(), None);
            assert_eq!(recorder.state("AwaitingRequest"), 2.0);

            // Polling an unchanged state must not count the same connection twice.
            assert_eq!(first.clone().now_or_never(), None);
            assert_eq!(recorder.state("AwaitingRequest"), 2.0);

            let (response_tx, mut response_rx) = oneshot::channel();
            client_tx
                .try_send(ClientRequest {
                    request: Request::Peers,
                    tx: response_tx,
                    span: Span::none(),
                })
                .expect("the connection is listening for client requests");
            assert_eq!(first.clone().now_or_never(), None);
            assert_eq!(
                outbound_messages.try_recv().expect("the request was sent"),
                Message::GetAddr,
            );
            assert_eq!(first.clone().now_or_never(), None);
            assert_eq!(recorder.state("AwaitingRequest"), 1.0);
            assert_eq!(recorder.state("AwaitingResponse(Peers)"), 1.0);

            peer_tx
                .try_send(Ok(Message::Addr(Vec::new())))
                .expect("the connection is listening for peer messages");
            assert_eq!(first.clone().now_or_never(), None);
            assert_eq!(
                response_rx
                    .try_recv()
                    .expect("the response channel is open")
                    .expect("the response was sent")
                    .expect("the peer returned a valid response"),
                Response::Peers(Vec::new()),
            );
            assert_eq!(recorder.state("AwaitingRequest"), 2.0);
            assert_eq!(recorder.state("AwaitingResponse(Peers)"), 0.0);

            // Exercise both normal disconnects and cancellation of a live connection.
            if cycle % 2 == 0 {
                peer_tx.close_channel();
                assert_eq!(first.clone().now_or_never(), Some(()));
            }
            drop(first);
            assert_eq!(recorder.state("AwaitingRequest"), 1.0);

            // Distinct transport error messages must not create distinct state series.
            idle_peer_tx
                .try_send(Err(
                    std::io::Error::other(format!("peer failure {cycle}")).into()
                ))
                .expect("the idle connection is listening for peer messages");
            assert_eq!(second.clone().now_or_never(), Some(()));
            drop(second);
            drop(new_test_connection().0);

            let gauges = recorder
                .gauges
                .lock()
                .expect("test recorder mutex is unpoisoned");
            assert!(gauges
                .values()
                .all(|value| f64::from_bits(value.load(Ordering::Relaxed)) == 0.0));
            assert_eq!(*series_count.get_or_insert(gauges.len()), gauges.len());
        }
    });
}

#[test]
fn connection_state_commands_omit_serialization_details() {
    for detail in ["first peer failure", "second peer failure"] {
        let handler = Handler::Finished(Err(PeerError::Serialization(
            std::io::Error::other(detail).into(),
        )));
        assert_eq!(handler.command(), "Finished(Serialization)");
        assert!(
            handler.to_string().contains(detail),
            "logs retain error details",
        );
    }
}

/// Bound block requests before inbound dispatch without capping transactions or counting duplicates.
#[tokio::test]
async fn getdata_block_hashes_are_bounded_before_dispatch() {
    let _init_guard = zebra_test::init();

    tokio::time::timeout(Duration::from_secs(10), async {
        let blocks: Vec<_> = (0u64..50_000)
            .map(|index| {
                let mut hash = [0; 32];
                hash[..8].copy_from_slice(&index.to_le_bytes());
                InventoryHash::Block(block::Hash(hash))
            })
            .collect();
        let transactions: Vec<_> = (0..32)
            .map(|index| InventoryHash::Tx(transaction::Hash([index; 32])))
            .chain(std::iter::once(InventoryHash::Wtx(transaction::WtxId {
                id: transaction::Hash([32; 32]),
                auth_digest: transaction::AuthDigest([33; 32]),
            })))
            .collect();
        let ignored = [
            InventoryHash::Error,
            InventoryHash::FilteredBlock(block::Hash([255; 32])),
        ];
        let mixed: Vec<_> = transactions
            .iter()
            .chain(&ignored)
            .chain(&blocks[..32])
            .copied()
            .collect();
        let duplicates: Vec<_> = std::iter::repeat_n(blocks[0], 32)
            .chain(blocks[..GETDATA_MAX_BLOCK_COUNT].iter().copied())
            .collect();

        for items in [
            blocks[..1].to_vec(),
            blocks[..GETDATA_MAX_BLOCK_COUNT].to_vec(),
            blocks[..=GETDATA_MAX_BLOCK_COUNT].to_vec(),
            blocks,
            duplicates,
            mixed,
            transactions,
            ignored.to_vec(),
            Vec::new(),
        ] {
            // The connection keeps the first distinct block hashes, in inventory order.
            let mut expected_blocks = HashSet::new();
            for hash in items.iter().filter_map(InventoryHash::block_hash) {
                if expected_blocks.len() == GETDATA_MAX_BLOCK_COUNT {
                    break;
                }
                expected_blocks.insert(hash);
            }
            let expected_transactions: HashSet<_> = items
                .iter()
                .filter_map(InventoryHash::unmined_tx_id)
                .collect();
            let (mut connection, _client_tx, mut inbound_service, _outbound, _error_slot) =
                new_test_connection();
            let message = Message::GetData(items);

            if expected_blocks.is_empty() && expected_transactions.is_empty() {
                assert_eq!(
                    connection.handle_message_as_request(message.clone()).await,
                    Some(message),
                );
                inbound_service.expect_no_requests().await;
                continue;
            }

            let (_, unhandled) = tokio::join!(
                async {
                    let request = inbound_service.expect_request_that(|_| true).await;
                    match request.request() {
                        Request::BlocksByHash(hashes) => {
                            assert!(
                                !expected_blocks.is_empty(),
                                "transactions stay transactions"
                            );
                            assert_eq!(
                                hashes, &expected_blocks,
                                "block requests must keep the first distinct hashes, bounded \
                                 before dispatch",
                            );
                        }
                        Request::TransactionsById(ids) => {
                            assert!(expected_blocks.is_empty(), "blocks take priority");
                            assert_eq!(ids, &expected_transactions);
                        }
                        request => panic!("unexpected inbound request: {request:?}"),
                    }
                    request.respond(Response::Nil);
                },
                connection.handle_message_as_request(message),
            );
            assert_eq!(unhandled, None);
        }
    })
    .await
    .expect("getdata dispatch finishes within the timeout");
}

/// Test that the connection run loop works as a future
#[tokio::test]
async fn connection_run_loop_ok() {
    let _init_guard = zebra_test::init();

    // The real stream and sink are from a split TCP connection,
    // but that doesn't change how the state machine behaves.
    let (peer_tx, peer_rx) = mpsc::channel(1);

    let (connection, client_tx, mut inbound_service, mut peer_outbound_messages, shared_error_slot) =
        new_test_connection();

    let connection = connection.run(peer_rx);

    // The run loop will wait forever for a request from Zebra or the peer,
    // without any errors, channel closes, or bytes written.
    //
    // But the connection closes if we drop the future, so we avoid the drop by cloning it.
    let connection = connection.shared();
    let connection_guard = connection.clone();
    let result = connection.now_or_never();
    assert_eq!(result, None);

    let error = shared_error_slot.try_get_error();
    assert!(error.is_none(), "unexpected error: {error:?}");

    assert!(!client_tx.is_closed());
    assert!(!peer_tx.is_closed());

    inbound_service.expect_no_requests().await;

    // We need to drop the future, because it holds a mutable reference to the bytes.
    std::mem::drop(connection_guard);
    let outbound_message = peer_outbound_messages.next().await;
    assert_eq!(outbound_message, None);
}

/// Test that the connection run loop works as a spawned task
#[tokio::test]
async fn connection_run_loop_spawn_ok() {
    let _init_guard = zebra_test::init();

    // The real stream and sink are from a split TCP connection,
    // but that doesn't change how the state machine behaves.
    let (peer_tx, peer_rx) = mpsc::channel(1);

    let (connection, client_tx, mut inbound_service, mut peer_outbound_messages, shared_error_slot) =
        new_test_connection();

    // Spawn the connection run loop
    let mut connection_join_handle = tokio::spawn(connection.run(peer_rx));

    let error = shared_error_slot.try_get_error();
    assert!(error.is_none(), "unexpected error: {error:?}");

    assert!(!client_tx.is_closed());
    assert!(!peer_tx.is_closed());

    inbound_service.expect_no_requests().await;

    // Make sure that the connection did not:
    // - panic, or
    // - return.
    //
    // This test doesn't cause any fatal errors,
    // so returning would be incorrect behaviour.
    let connection_result = futures::poll!(&mut connection_join_handle);
    assert!(
        matches!(connection_result, Poll::Pending),
        "unexpected run loop termination: {connection_result:?}",
    );

    // We need to abort the connection, because it holds a lock on the outbound channel.
    connection_join_handle.abort();
    let outbound_message = peer_outbound_messages.next().await;
    assert_eq!(outbound_message, None);
}

/// Test that the connection run loop works as a spawned task with messages in and out
#[tokio::test]
async fn connection_run_loop_message_ok() {
    let _init_guard = zebra_test::init();

    tokio::time::pause();

    // The real stream and sink are from a split TCP connection,
    // but that doesn't change how the state machine behaves.
    let (mut peer_tx, peer_rx) = mpsc::channel(1);

    let (
        connection,
        mut client_tx,
        mut inbound_service,
        mut peer_outbound_messages,
        shared_error_slot,
    ) = new_test_connection();

    // Spawn the connection run loop
    let mut connection_join_handle = tokio::spawn(connection.run(peer_rx));

    // Simulate a message send and receive
    let (request_tx, mut request_rx) = oneshot::channel();
    let request = ClientRequest {
        request: Request::Peers,
        tx: request_tx,
        span: Span::current(),
    };

    client_tx
        .try_send(request)
        .expect("internal request channel is valid");
    let outbound_message = peer_outbound_messages.next().await;
    assert_eq!(outbound_message, Some(Message::GetAddr));

    peer_tx
        .try_send(Ok(Message::Addr(Vec::new())))
        .expect("peer inbound response channel is valid");

    // give the event loop time to run
    tokio::task::yield_now().await;
    let peer_response = request_rx.try_recv();
    assert_eq!(
        peer_response
            .expect("peer internal response channel is valid")
            .expect("response is present")
            .expect("response is a message (not an error)"),
        Response::Peers(Vec::new()),
    );

    let error = shared_error_slot.try_get_error();
    assert!(error.is_none(), "unexpected error: {error:?}");

    assert!(!client_tx.is_closed());
    assert!(!peer_tx.is_closed());

    inbound_service.expect_no_requests().await;

    // Make sure that the connection did not:
    // - panic, or
    // - return.
    //
    // This test doesn't cause any fatal errors,
    // so returning would be incorrect behaviour.
    let connection_result = futures::poll!(&mut connection_join_handle);
    assert!(
        matches!(connection_result, Poll::Pending),
        "unexpected run loop termination: {connection_result:?}",
    );

    // We need to abort the connection, because it holds a lock on the outbound channel.
    connection_join_handle.abort();
    let outbound_message = peer_outbound_messages.next().await;
    assert_eq!(outbound_message, None);
}

/// Public clients can send maintenance requests without panicking or writing to the peer.
#[tokio::test(start_paused = true)]
async fn client_poll_peer_set_returns_nil() {
    use tower::{Service, ServiceExt};

    let _init_guard = zebra_test::init();
    let (connection, client_tx, _inbound_service, mut outbound, error_slot) = new_test_connection();
    let (mut client, _harness) = crate::peer::ClientTestHarness::build().finish();
    client.server_tx = client_tx;
    client.error_slot = error_slot.clone();
    let connection_task = tokio::spawn(connection.run(futures::stream::pending()));

    let response = tokio::time::timeout(Duration::from_secs(1), async {
        client
            .ready()
            .await
            .unwrap()
            .call(Request::PollPeerSet)
            .await
    })
    .await
    .expect("maintenance requests must finish without a peer response")
    .expect("maintenance requests must succeed");
    assert_eq!(response, Response::Nil);
    assert!(outbound.next().now_or_never().is_none());
    assert!(error_slot.try_get_error().is_none());

    connection_task.abort();
    assert!(connection_task.await.unwrap_err().is_cancelled());
}

/// An empty mempool reply releases the connection before the request timeout.
#[tokio::test(start_paused = true)]
async fn empty_mempool_reply_unblocks_queued_block_request() {
    let _init_guard = zebra_test::init();
    let (mut peer_tx, peer_rx) = mpsc::channel(1);
    let (connection, mut client_tx, _inbound_service, mut outbound, error_slot) =
        new_test_connection();
    let connection_task = tokio::spawn(connection.run(peer_rx));

    let (mempool_tx, mempool_rx) = oneshot::channel();
    client_tx
        .try_send(ClientRequest {
            request: Request::MempoolTransactionIds,
            tx: mempool_tx,
            span: Span::current(),
        })
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), outbound.next())
            .await
            .unwrap(),
        Some(Message::Mempool),
    );

    let hash = zebra_chain::block::Hash([1; 32]);
    let (block_tx, block_rx) = oneshot::channel();
    client_tx
        .try_send(ClientRequest {
            request: Request::BlockDownload {
                hash,
                advertiser: None,
            },
            tx: block_tx,
            span: Span::current(),
        })
        .unwrap();
    assert!(outbound.next().now_or_never().is_none());

    peer_tx.send(Ok(Message::Inv(Vec::new()))).await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        assert_eq!(
            mempool_rx.await.unwrap().unwrap(),
            Response::TransactionIds(Vec::new()),
        );
        assert_eq!(
            outbound.next().await,
            Some(Message::GetData(vec![InventoryHash::Block(hash)])),
        );
    })
    .await
    .expect("an empty mempool reply must release the queued block request without a timeout");

    assert!(error_slot.try_get_error().is_none());
    drop(block_rx);
    connection_task.abort();
    assert!(connection_task.await.unwrap_err().is_cancelled());
}

/// A late empty mempool reply must not finish a later block-locator request.
#[tokio::test(start_paused = true)]
async fn cancelled_mempool_reply_does_not_complete_find_blocks() {
    let _init_guard = zebra_test::init();
    let (mut peer_tx, peer_rx) = mpsc::channel(1);
    let (connection, mut client_tx, _inbound_service, mut outbound, error_slot) =
        new_test_connection();
    let connection_task = tokio::spawn(connection.run(peer_rx));

    let (mempool_tx, mempool_rx) = oneshot::channel();
    client_tx
        .try_send(ClientRequest {
            request: Request::MempoolTransactionIds,
            tx: mempool_tx,
            span: Span::current(),
        })
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), outbound.next())
            .await
            .unwrap(),
        Some(Message::Mempool),
    );
    drop(mempool_rx);

    let (find_tx, mut find_rx) = oneshot::channel();
    client_tx
        .send(ClientRequest {
            request: Request::FindBlocks {
                known_blocks: Vec::new(),
                stop: None,
            },
            tx: find_tx,
            span: Span::current(),
        })
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), outbound.next())
            .await
            .unwrap(),
        Some(Message::GetBlocks {
            known_blocks: Vec::new(),
            stop: None,
        }),
    );

    peer_tx.send(Ok(Message::Inv(Vec::new()))).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), &mut find_rx)
            .await
            .is_err(),
        "the late empty mempool reply must leave the block-locator request pending",
    );

    let hashes = vec![
        zebra_chain::block::Hash([1; 32]),
        zebra_chain::block::Hash([2; 32]),
    ];
    peer_tx
        .send(Ok(Message::Inv(
            hashes.iter().copied().map(InventoryHash::Block).collect(),
        )))
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), find_rx)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Response::BlockHashes(hashes),
    );

    assert!(error_slot.try_get_error().is_none());
    connection_task.abort();
    assert!(connection_task.await.unwrap_err().is_cancelled());
}

/// An empty `getblocks` result sends nothing, so peers can't take it for an empty mempool reply,
/// while a nonempty result is still sent as an inventory.
#[tokio::test(start_paused = true)]
async fn empty_find_blocks_result_sends_no_inventory() {
    let _init_guard = zebra_test::init();
    let (mut peer_tx, peer_rx) = mpsc::channel(1);
    let (connection, _client_tx, mut inbound_service, mut outbound, error_slot) =
        new_test_connection();
    let connection_task = tokio::spawn(connection.run(peer_rx));
    let get_blocks = Message::GetBlocks {
        known_blocks: Vec::new(),
        stop: None,
    };
    let find_blocks = Request::FindBlocks {
        known_blocks: Vec::new(),
        stop: None,
    };

    peer_tx.send(Ok(get_blocks.clone())).await.unwrap();
    inbound_service
        .expect_request(find_blocks.clone())
        .await
        .respond(Response::BlockHashes(Vec::new()));
    assert!(
        tokio::time::timeout(Duration::from_secs(1), outbound.next())
            .await
            .is_err(),
        "an empty getblocks result must not be sent as an empty inventory",
    );

    let hash = zebra_chain::block::Hash([1; 32]);
    peer_tx.send(Ok(get_blocks)).await.unwrap();
    inbound_service
        .expect_request(find_blocks)
        .await
        .respond(Response::BlockHashes(vec![hash]));
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), outbound.next())
            .await
            .unwrap(),
        Some(Message::Inv(vec![InventoryHash::Block(hash)])),
    );

    assert!(error_slot.try_get_error().is_none());
    connection_task.abort();
    assert!(connection_task.await.unwrap_err().is_cancelled());
}

/// Dedicated block adverts preserve the ordinary request counter and cancellation labels.
#[test]
fn block_advert_request_metrics_include_cancellation() {
    let (runtime, _init_guard) = zebra_test::init_async();
    let recorder = ConnectionMetricsRecorder::default();

    metrics::with_local_recorder(&recorder, || {
        runtime.block_on(async {
            tokio::time::pause();
            tokio::time::timeout(Duration::from_secs(1), async {
                let (mut connection, _client_tx, _service, mut outbound_messages, _error_slot) =
                    new_test_connection();
                let hash = block::Hash([1; 32]);
                let (result, delivery) = tokio::sync::oneshot::channel();
                let (_, message) = tokio::join!(
                    connection.send_block_advert(crate::peer_set::BlockAdvert { hash, result }),
                    outbound_messages.next(),
                );
                assert_eq!(
                    message,
                    Some(Message::Inv(vec![InventoryHash::Block(hash)]))
                );
                delivery
                    .await
                    .expect("the completed write sends an acknowledgement")
                    .expect("the connected test transport accepts the advert");

                let (result, delivery) = tokio::sync::oneshot::channel();
                drop(delivery);
                connection
                    .send_block_advert(crate::peer_set::BlockAdvert { hash, result })
                    .await;
                assert!(outbound_messages.try_recv().is_err());

                assert_eq!(
                    recorder.counter(Key::from_parts(
                        "zebra.net.out.requests",
                        &[("command", Request::AdvertiseBlock(hash, None).command())],
                    )),
                    1,
                );
                assert_eq!(
                    recorder.counter(Key::from_parts(
                        "zebra.net.out.requests.canceled",
                        &[("command", Request::AdvertiseBlockToAll(hash).command())],
                    )),
                    1,
                );
                assert_eq!(recorder.counter(Key::from_name("peer.canceled")), 1);
            })
            .await
            .expect("the local transport and canceled advert complete without remote responses");
        });
    });
}
/// Block adverts bypass pending responses without replacing their handlers or closing the client.
#[tokio::test]
async fn block_advert_while_awaiting_response() {
    let _init_guard = zebra_test::init();
    tokio::time::pause();

    tokio::time::timeout(Duration::from_secs(1), async {
        let (mut peer_tx, peer_rx) = mpsc::channel(1);
        let (
            mut connection,
            mut client_tx,
            _inbound_service,
            mut peer_outbound_messages,
            shared_error_slot,
        ) = new_test_connection();
        let (block_advert_tx, block_advert_rx) = tokio::sync::mpsc::channel(4);
        connection.block_advert_rx = block_advert_rx;
        let connection_task = tokio::spawn(connection.run(peer_rx));

        // Exercise the idle path before leaving an address request awaiting its response.
        let idle_hash = block::Hash([1; 32]);
        let (result, idle_delivery) = tokio::sync::oneshot::channel();
        block_advert_tx
            .try_send(crate::peer_set::BlockAdvert {
                hash: idle_hash,
                result,
            })
            .unwrap();
        assert_eq!(
            peer_outbound_messages.next().await,
            Some(Message::Inv(vec![InventoryHash::Block(idle_hash)]))
        );
        idle_delivery.await.unwrap().unwrap();

        let (request_tx, mut request_rx) = oneshot::channel();
        client_tx
            .try_send(ClientRequest {
                request: Request::Peers,
                tx: request_tx,
                span: Span::current(),
            })
            .unwrap();
        assert_eq!(peer_outbound_messages.next().await, Some(Message::GetAddr));

        let busy_hash = block::Hash([2; 32]);
        let (result, busy_delivery) = tokio::sync::oneshot::channel();
        block_advert_tx
            .try_send(crate::peer_set::BlockAdvert {
                hash: busy_hash,
                result,
            })
            .unwrap();
        assert_eq!(
            peer_outbound_messages.next().await,
            Some(Message::Inv(vec![InventoryHash::Block(busy_hash)]))
        );
        busy_delivery.await.unwrap().unwrap();
        assert!(request_rx.try_recv().unwrap().is_none());

        // Closing only the advert channel must leave the original request alive.
        drop(block_advert_tx);
        peer_tx.try_send(Ok(Message::Addr(Vec::new()))).unwrap();
        assert_eq!(
            request_rx.await.unwrap().unwrap(),
            Response::Peers(Vec::new())
        );
        assert!(shared_error_slot.try_get_error().is_none());

        drop(client_tx);
        connection_task.await.unwrap();
    })
    .await
    .expect("adverts and the original response finish before the request timeout");
}

/// A pending GetBlocks response must not be displaced by a simultaneous unsolicited advert.
#[tokio::test]
async fn getblocks_response_precedes_ready_block_advert() {
    let _init_guard = zebra_test::init();
    tokio::time::pause();

    tokio::time::timeout(Duration::from_secs(1), async {
        let (mut peer_tx, peer_rx) = mpsc::channel(1);
        let (
            mut connection,
            client_tx,
            mut inbound_service,
            mut peer_outbound_messages,
            shared_error_slot,
        ) = new_test_connection();
        let (block_advert_tx, block_advert_rx) = tokio::sync::mpsc::channel(4);
        connection.block_advert_rx = block_advert_rx;
        let response_hash = block::Hash([3; 32]);
        let advert_hash = block::Hash([4; 32]);

        // Queue both inputs before starting the loop, making selection order deterministic.
        peer_tx
            .try_send(Ok(Message::GetBlocks {
                known_blocks: Vec::new(),
                stop: None,
            }))
            .unwrap();
        let (result, _delivery) = tokio::sync::oneshot::channel();
        block_advert_tx
            .try_send(crate::peer_set::BlockAdvert {
                hash: advert_hash,
                result,
            })
            .unwrap();
        let connection_task = tokio::spawn(connection.run(peer_rx));

        tokio::join!(
            async {
                inbound_service
                    .expect_request(Request::FindBlocks {
                        known_blocks: Vec::new(),
                        stop: None,
                    })
                    .await
                    .respond(Response::BlockHashes(vec![response_hash]));
            },
            async {
                assert_eq!(
                    peer_outbound_messages.next().await,
                    Some(Message::Inv(vec![InventoryHash::Block(response_hash)]))
                );
                assert_eq!(
                    peer_outbound_messages.next().await,
                    Some(Message::Inv(vec![InventoryHash::Block(advert_hash)]))
                );
            }
        );
        assert!(shared_error_slot.try_get_error().is_none());

        drop(client_tx);
        connection_task.await.unwrap();
    })
    .await
    .expect("the response and advert are both delivered");
}

/// Test that the connection run loop fails correctly when dropped
#[tokio::test]
async fn connection_run_loop_future_drop() {
    let _init_guard = zebra_test::init();

    // The real stream and sink are from a split TCP connection,
    // but that doesn't change how the state machine behaves.
    let (peer_tx, peer_rx) = mpsc::channel(1);

    let (connection, client_tx, mut inbound_service, mut peer_outbound_messages, shared_error_slot) =
        new_test_connection();

    let connection = connection.run(peer_rx);

    // now_or_never implicitly drops the connection future.
    let result = connection.now_or_never();
    assert_eq!(result, None);

    let error = shared_error_slot.try_get_error();
    assert_eq!(
        error.expect("missing expected error").inner_debug(),
        "ConnectionDropped",
    );

    assert!(client_tx.is_closed());
    assert!(peer_tx.is_closed());

    inbound_service.expect_no_requests().await;

    let outbound_message = peer_outbound_messages.next().await;
    assert_eq!(outbound_message, None);
}

/// Test that the connection run loop fails correctly when the internal client closes the connection channel
#[tokio::test]
async fn connection_run_loop_client_close() {
    let _init_guard = zebra_test::init();

    // The real stream and sink are from a split TCP connection,
    // but that doesn't change how the state machine behaves.
    let (peer_tx, peer_rx) = mpsc::channel(1);

    let (
        connection,
        mut client_tx,
        mut inbound_service,
        mut peer_outbound_messages,
        shared_error_slot,
    ) = new_test_connection();

    let connection = connection.run(peer_rx);

    // Explicitly close the client channel.
    client_tx.close_channel();

    // If we drop the future, the connection will close anyway, so we avoid the drop by cloning it.
    let connection = connection.shared();
    let connection_guard = connection.clone();
    let result = connection.now_or_never();
    assert_eq!(result, Some(()));

    let error = shared_error_slot.try_get_error();
    assert_eq!(
        error.expect("missing expected error").inner_debug(),
        "ClientDropped",
    );

    assert!(client_tx.is_closed());
    assert!(peer_tx.is_closed());

    inbound_service.expect_no_requests().await;

    // We need to drop the future, because it holds a mutable reference to the bytes.
    std::mem::drop(connection_guard);
    let outbound_message = peer_outbound_messages.next().await;
    assert_eq!(outbound_message, None);
}

/// Test that the connection run loop fails correctly when the internal client drops the connection channel
#[tokio::test]
async fn connection_run_loop_client_drop() {
    let _init_guard = zebra_test::init();

    // The real stream and sink are from a split TCP connection,
    // but that doesn't change how the state machine behaves.
    let (peer_tx, peer_rx) = mpsc::channel(1);

    let (connection, client_tx, mut inbound_service, mut peer_outbound_messages, shared_error_slot) =
        new_test_connection();

    let connection = connection.run(peer_rx);

    // Drop the client channel.
    std::mem::drop(client_tx);

    // If we drop the future, the connection will close anyway, so we avoid the drop by cloning it.
    let connection = connection.shared();
    let connection_guard = connection.clone();
    let result = connection.now_or_never();
    assert_eq!(result, Some(()));

    let error = shared_error_slot.try_get_error();
    assert_eq!(
        error.expect("missing expected error").inner_debug(),
        "ClientDropped",
    );

    assert!(peer_tx.is_closed());

    inbound_service.expect_no_requests().await;

    // We need to drop the future, because it holds a mutable reference to the bytes.
    std::mem::drop(connection_guard);
    let outbound_message = peer_outbound_messages.next().await;
    assert_eq!(outbound_message, None);
}

/// Test that the connection run loop fails correctly when the peer channel is closed.
/// (We're not sure if tokio closes or drops the TcpStream when the TCP connection closes.)
#[tokio::test]
async fn connection_run_loop_inbound_close() {
    let _init_guard = zebra_test::init();

    // The real stream and sink are from a split TCP connection,
    // but that doesn't change how the state machine behaves.
    let (mut peer_tx, peer_rx) = mpsc::channel(1);

    let (connection, client_tx, mut inbound_service, mut peer_outbound_messages, shared_error_slot) =
        new_test_connection();

    let connection = connection.run(peer_rx);

    // Explicitly close the inbound peer channel.
    peer_tx.close_channel();

    // If we drop the future, the connection will close anyway, so we avoid the drop by cloning it.
    let connection = connection.shared();
    let connection_guard = connection.clone();
    let result = connection.now_or_never();
    assert_eq!(result, Some(()));

    let error = shared_error_slot.try_get_error();
    assert_eq!(
        error.expect("missing expected error").inner_debug(),
        "ConnectionClosed",
    );

    assert!(client_tx.is_closed());
    assert!(peer_tx.is_closed());

    inbound_service.expect_no_requests().await;

    // We need to drop the future, because it holds a mutable reference to the bytes.
    std::mem::drop(connection_guard);
    let outbound_message = peer_outbound_messages.next().await;
    assert_eq!(outbound_message, None);
}

/// Test that the connection run loop fails correctly when the peer channel is dropped
/// (We're not sure if tokio closes or drops the TcpStream when the TCP connection closes.)
#[tokio::test]
async fn connection_run_loop_inbound_drop() {
    let _init_guard = zebra_test::init();

    // The real stream and sink are from a split TCP connection,
    // but that doesn't change how the state machine behaves.
    let (peer_tx, peer_rx) = mpsc::channel(1);

    let (connection, client_tx, mut inbound_service, mut peer_outbound_messages, shared_error_slot) =
        new_test_connection();

    let connection = connection.run(peer_rx);

    // Drop the inbound peer channel.
    std::mem::drop(peer_tx);

    // If we drop the future, the connection will close anyway, so we avoid the drop by cloning it.
    let connection = connection.shared();
    let connection_guard = connection.clone();
    let result = connection.now_or_never();
    assert_eq!(result, Some(()));

    let error = shared_error_slot.try_get_error();
    assert_eq!(
        error.expect("missing expected error").inner_debug(),
        "ConnectionClosed",
    );

    assert!(client_tx.is_closed());

    inbound_service.expect_no_requests().await;

    // We need to drop the future, because it holds a mutable reference to the bytes.
    std::mem::drop(connection_guard);
    let outbound_message = peer_outbound_messages.next().await;
    assert_eq!(outbound_message, None);
}

/// Test that the connection run loop fails correctly on internal connection errors.
#[tokio::test]
async fn connection_run_loop_failed() {
    let _init_guard = zebra_test::init();

    // The real stream and sink are from a split TCP connection,
    // but that doesn't change how the state machine behaves.
    let (peer_tx, peer_rx) = mpsc::channel(1);

    let (
        mut connection,
        client_tx,
        mut inbound_service,
        mut peer_outbound_messages,
        shared_error_slot,
    ) = new_test_connection();

    // Simulate an internal connection error.
    connection.state = State::Failed;
    shared_error_slot
        .try_update_error(PeerError::Overloaded.into())
        .expect("unexpected previous error in tests");

    let connection = connection.run(peer_rx);

    // If we drop the future, the connection will close anyway, so we avoid the drop by cloning it.
    let connection = connection.shared();
    let connection_guard = connection.clone();
    let result = connection.now_or_never();
    // Because the peer error mutex is a sync mutex,
    // the connection can't exit until it reaches the outer async loop.
    assert_eq!(result, Some(()));

    let error = shared_error_slot.try_get_error();
    assert_eq!(
        error.expect("missing expected error").inner_debug(),
        "Overloaded",
    );

    assert!(client_tx.is_closed());
    assert!(peer_tx.is_closed());

    inbound_service.expect_no_requests().await;

    // We need to drop the future, because it holds a mutable reference to the bytes.
    std::mem::drop(connection_guard);
    let outbound_message = peer_outbound_messages.next().await;
    assert_eq!(outbound_message, None);
}

/// Test that the connection run loop fails correctly when sending a message to a peer times out,
/// but we are not expecting a response message from the peer.
#[tokio::test]
async fn connection_run_loop_send_timeout_nil_response() {
    let _init_guard = zebra_test::init();

    tokio::time::pause();

    // The real stream and sink are from a split TCP connection,
    // but that doesn't change how the state machine behaves.
    let (peer_tx, peer_rx) = mpsc::channel(1);

    let (
        connection,
        mut client_tx,
        mut inbound_service,
        mut peer_outbound_messages,
        shared_error_slot,
    ) = new_test_connection();

    // Spawn the connection run loop
    let mut connection_join_handle = tokio::spawn(connection.run(peer_rx));

    // Simulate a message send timeout
    let (request_tx, mut request_rx) = oneshot::channel();
    let request = ClientRequest {
        request: Request::AdvertiseTransactionIds(HashSet::new(), None),
        tx: request_tx,
        span: Span::current(),
    };

    client_tx.try_send(request).expect("channel is valid");

    // Make the send timeout
    tokio::time::sleep(REQUEST_TIMEOUT + Duration::from_secs(1)).await;

    // Send timeouts close the connection
    let error = shared_error_slot.try_get_error();
    assert_eq!(
        error.expect("missing expected error").inner_debug(),
        "ConnectionSendTimeout",
    );

    let outbound_message = peer_outbound_messages.next().await;
    assert_eq!(outbound_message, Some(Message::Inv(Vec::new())));

    let peer_response = request_rx.try_recv();
    assert_eq!(
        peer_response
            .expect("peer internal response channel is valid")
            .expect("response is present")
            .expect_err("response is an error (not a message)")
            .inner_debug(),
        "ConnectionSendTimeout",
    );

    assert!(client_tx.is_closed());
    assert!(peer_tx.is_closed());

    inbound_service.expect_no_requests().await;

    // Make sure that the connection finished, but did not panic.
    let connection_result = futures::poll!(&mut connection_join_handle);
    assert!(
        matches!(connection_result, Poll::Ready(Ok(()))),
        "expected run loop termination, but run loop continued: {connection_result:?}",
    );

    let outbound_message = peer_outbound_messages.next().await;
    assert_eq!(outbound_message, None);
}

/// Test that the connection run loop fails correctly when sending a message to a peer times out,
/// and we are expecting a response message from the peer.
#[tokio::test]
async fn connection_run_loop_send_timeout_expect_response() {
    let _init_guard = zebra_test::init();

    tokio::time::pause();

    // The real stream and sink are from a split TCP connection,
    // but that doesn't change how the state machine behaves.
    let (peer_tx, peer_rx) = mpsc::channel(1);

    let (
        connection,
        mut client_tx,
        mut inbound_service,
        mut peer_outbound_messages,
        shared_error_slot,
    ) = new_test_connection();

    // Spawn the connection run loop
    let mut connection_join_handle = tokio::spawn(connection.run(peer_rx));

    // Simulate a message send timeout
    let (request_tx, mut request_rx) = oneshot::channel();
    let request = ClientRequest {
        request: Request::Peers,
        tx: request_tx,
        span: Span::current(),
    };

    client_tx.try_send(request).expect("channel is valid");

    // Make the send timeout
    tokio::time::sleep(REQUEST_TIMEOUT + Duration::from_secs(1)).await;

    // Send timeouts close the connection
    let error = shared_error_slot.try_get_error();
    assert_eq!(
        error.expect("missing expected error").inner_debug(),
        "ConnectionSendTimeout",
    );

    let outbound_message = peer_outbound_messages.next().await;
    assert_eq!(outbound_message, Some(Message::GetAddr));

    let peer_response = request_rx.try_recv();
    assert_eq!(
        peer_response
            .expect("peer internal response channel is valid")
            .expect("response is present")
            .expect_err("response is an error (not a message)")
            .inner_debug(),
        "ConnectionSendTimeout",
    );

    assert!(client_tx.is_closed());
    assert!(peer_tx.is_closed());

    inbound_service.expect_no_requests().await;

    // Make sure that the connection finished, but did not panic.
    let connection_result = futures::poll!(&mut connection_join_handle);
    assert!(
        matches!(connection_result, Poll::Ready(Ok(()))),
        "expected run loop termination, but run loop continued: {connection_result:?}",
    );

    let outbound_message = peer_outbound_messages.next().await;
    assert_eq!(outbound_message, None);
}

/// Test that the connection returns an error to the client, rather than panicking,
/// when the connection task is cancelled while it is sending a message to a peer.
///
/// Regression test for [GHSA-6v36-c42v-v98p].
///
/// [GHSA-6v36-c42v-v98p]: https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-6v36-c42v-v98p
#[tokio::test]
async fn connection_run_loop_cancelled_during_send() {
    let _init_guard = zebra_test::init();

    tokio::time::pause();

    // The real stream and sink are from a split TCP connection,
    // but that doesn't change how the state machine behaves.
    let (_peer_tx, peer_rx) = mpsc::channel(1);

    let (
        connection,
        mut client_tx,
        mut inbound_service,
        mut peer_outbound_messages,
        shared_error_slot,
    ) = new_test_connection();

    // Spawn the connection run loop
    let connection_join_handle = tokio::spawn(connection.run(peer_rx));

    let (request_tx, mut request_rx) = oneshot::channel();
    let request = ClientRequest {
        request: Request::AdvertiseTransactionIds(HashSet::new(), None),
        tx: request_tx,
        span: Span::current(),
    };

    client_tx.try_send(request).expect("channel is valid");

    // The peer isn't reading messages, so the send blocks.
    // Let the connection start sending, but stop before the send times out.
    tokio::time::sleep(REQUEST_TIMEOUT / 2).await;

    let error = shared_error_slot.try_get_error();
    assert!(error.is_none(), "unexpected error: {error:?}");
    assert!(
        matches!(request_rx.try_recv(), Ok(None)),
        "the request should still be sending",
    );

    // Simulate `Client::drop()`, which sets the error slot, then aborts the connection task.
    shared_error_slot
        .try_update_error(PeerError::ClientDropped.into())
        .expect("the connection hasn't errored yet");
    connection_join_handle.abort();

    let connection_result = connection_join_handle.await;
    assert!(
        connection_result
            .as_ref()
            .is_err_and(|error| error.is_cancelled()),
        "expected cancelled run loop, but it panicked or finished: {connection_result:?}",
    );

    let peer_response = request_rx.try_recv();
    assert_eq!(
        peer_response
            .expect("response sender was used before it was dropped")
            .expect("response is present")
            .expect_err("response is an error (not a message)")
            .inner_debug(),
        "ClientDropped",
    );

    assert!(client_tx.is_closed());

    inbound_service.expect_no_requests().await;

    let outbound_message = peer_outbound_messages.next().await;
    assert_eq!(outbound_message, Some(Message::Inv(Vec::new())));

    let outbound_message = peer_outbound_messages.next().await;
    assert_eq!(outbound_message, None);
}

/// Test that the connection run loop continues but returns an error to the client,
/// when a peer accepts a message, but does not send an expected response.
#[tokio::test]
async fn connection_run_loop_receive_timeout() {
    let _init_guard = zebra_test::init();

    tokio::time::pause();

    // The real stream and sink are from a split TCP connection,
    // but that doesn't change how the state machine behaves.
    let (peer_tx, peer_rx) = mpsc::channel(1);

    let (
        connection,
        mut client_tx,
        mut inbound_service,
        mut peer_outbound_messages,
        shared_error_slot,
    ) = new_test_connection();

    // Spawn the connection run loop
    let mut connection_join_handle = tokio::spawn(connection.run(peer_rx));

    // Simulate a message receive timeout
    let (request_tx, mut request_rx) = oneshot::channel();
    let request = ClientRequest {
        request: Request::Peers,
        tx: request_tx,
        span: Span::current(),
    };

    client_tx.try_send(request).expect("channel is valid");
    let outbound_message = peer_outbound_messages.next().await;
    assert_eq!(outbound_message, Some(Message::GetAddr));

    // Make the receive timeout
    tokio::time::sleep(REQUEST_TIMEOUT + Duration::from_secs(1)).await;

    // Receive timeouts don't close the connection
    let error = shared_error_slot.try_get_error();
    assert!(error.is_none(), "unexpected error: {error:?}");

    assert!(!client_tx.is_closed());
    assert!(!peer_tx.is_closed());

    let peer_response = request_rx.try_recv();
    assert_eq!(
        peer_response
            .expect("peer internal response channel is valid")
            .expect("response is present")
            .expect_err("response is an error (not a message)")
            .inner_debug(),
        "ConnectionReceiveTimeout",
    );

    inbound_service.expect_no_requests().await;

    // Make sure that the connection did not:
    // - panic, or
    // - return.
    //
    // This test doesn't cause any fatal errors,
    // so returning would be incorrect behaviour.
    let connection_result = futures::poll!(&mut connection_join_handle);
    assert!(
        matches!(connection_result, Poll::Pending),
        "unexpected run loop termination: {connection_result:?}",
    );

    // We need to abort the connection, because it holds a lock on the outbound channel.
    connection_join_handle.abort();
    let outbound_message = peer_outbound_messages.next().await;
    assert_eq!(outbound_message, None);
}

/// Check basic properties of overload probabilities
#[test]
fn overload_probability_reduces_over_time() {
    let now = Instant::now();

    // Edge case: previous is in the future due to OS monotonic clock bugs
    let prev = now + Duration::from_secs(1);
    assert_eq!(
        overload_drop_connection_probability(now, Some(prev)),
        MAX_OVERLOAD_DROP_PROBABILITY,
        "if the overload time is in the future (OS bugs?), it should have maximum drop probability",
    );

    // Overload/DoS case/edge case: rapidly repeated overloads
    let prev = now;
    assert_eq!(
        overload_drop_connection_probability(now, Some(prev)),
        MAX_OVERLOAD_DROP_PROBABILITY,
        "if the overload times are the same, overloads should have maximum drop probability",
    );

    // Overload/DoS case: rapidly repeated overloads
    let prev = now - Duration::from_micros(1);
    let drop_probability = overload_drop_connection_probability(now, Some(prev));
    assert!(
        drop_probability <= MAX_OVERLOAD_DROP_PROBABILITY,
        "if the overloads are very close together, drops can optionally decrease: {drop_probability} <= {MAX_OVERLOAD_DROP_PROBABILITY}",
    );
    assert!(
        MAX_OVERLOAD_DROP_PROBABILITY - drop_probability < 0.001,
        "if the overloads are very close together, drops can only decrease slightly: {drop_probability}",
    );
    let last_probability = drop_probability;

    // Overload/DoS case: rapidly repeated overloads
    let prev = now - Duration::from_millis(1);
    let drop_probability = overload_drop_connection_probability(now, Some(prev));
    assert!(
        drop_probability < last_probability,
        "if the overloads decrease, drops should decrease: {drop_probability} < {last_probability}",
    );
    assert!(
        MAX_OVERLOAD_DROP_PROBABILITY - drop_probability < 0.001,
        "if the overloads are very close together, drops can only decrease slightly: {drop_probability}",
    );
    let last_probability = drop_probability;

    // Overload/DoS case: rapidly repeated overloads
    let prev = now - Duration::from_millis(10);
    let drop_probability = overload_drop_connection_probability(now, Some(prev));
    assert!(
        drop_probability < last_probability,
        "if the overloads decrease, drops should decrease: {drop_probability} < {last_probability}",
    );
    assert!(
        MAX_OVERLOAD_DROP_PROBABILITY - drop_probability < 0.001,
        "if the overloads are very close together, drops can only decrease slightly: {drop_probability}",
    );
    let last_probability = drop_probability;

    // Overload case: frequent overloads
    let prev = now - Duration::from_millis(100);
    let drop_probability = overload_drop_connection_probability(now, Some(prev));
    assert!(
        drop_probability < last_probability,
        "if the overloads decrease, drops should decrease: {drop_probability} < {last_probability}",
    );
    assert!(
        MAX_OVERLOAD_DROP_PROBABILITY - drop_probability < 0.01,
        "if the overloads are very close together, drops can only decrease slightly: {drop_probability}",
    );
    let last_probability = drop_probability;

    // Overload case: occasional but repeated overloads
    let prev = now - Duration::from_secs(1);
    let drop_probability = overload_drop_connection_probability(now, Some(prev));
    assert!(
        drop_probability < last_probability,
        "if the overloads decrease, drops should decrease: {drop_probability} < {last_probability}",
    );
    assert!(
        MAX_OVERLOAD_DROP_PROBABILITY - drop_probability > 0.4,
        "if the overloads are distant, drops should decrease a lot: {drop_probability}",
    );
    let last_probability = drop_probability;

    // Overload case: occasional overloads
    let prev = now - Duration::from_secs(5);
    let drop_probability = overload_drop_connection_probability(now, Some(prev));
    assert!(
        drop_probability < last_probability,
        "if the overloads decrease, drops should decrease: {drop_probability} < {last_probability}",
    );
    assert_eq!(
        drop_probability, MIN_OVERLOAD_DROP_PROBABILITY,
        "if overloads are far apart, drops should have minimum drop probability: {drop_probability}",
    );
    let _last_probability = drop_probability;

    // Base case: infrequent overloads
    let prev = now - Duration::from_secs(10);
    let drop_probability = overload_drop_connection_probability(now, Some(prev));
    assert_eq!(
        drop_probability, MIN_OVERLOAD_DROP_PROBABILITY,
        "if overloads are far apart, drops should have minimum drop probability: {drop_probability}",
    );

    // Base case: no previous overload
    let drop_probability = overload_drop_connection_probability(now, None);
    assert_eq!(
        drop_probability, MIN_OVERLOAD_DROP_PROBABILITY,
        "if there is no previous overload time, overloads should have minimum drop probability: {drop_probability}",
    );
}

/// Test that connections are randomly terminated in response to `Overloaded` errors.
///
/// TODO: do a similar test on the real service stack created in the `start` command.
#[tokio::test(start_paused = true)]
async fn connection_is_randomly_disconnected_on_overload() {
    let _init_guard = zebra_test::init();

    // All peer traffic uses in-memory channels; preserve the waits using virtual time.
    // The number of times we repeat the test
    const TEST_RUNS: usize = 220;
    // The expected number of tests before a test failure due to random chance.
    // Based on 10 tests per PR, 100 PR pushes per week, 50 weeks per year.
    const TESTS_BEFORE_FAILURE: f32 = 50_000.0;

    let test_runs = TEST_RUNS.try_into().expect("constant fits in i32");
    // The probability of random test failure is:
    // MIN_OVERLOAD_DROP_PROBABILITY^TEST_RUNS + MAX_OVERLOAD_DROP_PROBABILITY^TEST_RUNS
    assert!(
        1.0 / MIN_OVERLOAD_DROP_PROBABILITY.powi(test_runs) > TESTS_BEFORE_FAILURE,
        "not enough test runs: failures must be frequent enough to happen in almost all tests"
    );
    assert!(
        1.0 / MAX_OVERLOAD_DROP_PROBABILITY.powi(test_runs) > TESTS_BEFORE_FAILURE,
        "not enough test runs: successes must be frequent enough to happen in almost all tests"
    );

    let mut connection_continues = 0;
    let mut connection_closes = 0;

    for _ in 0..TEST_RUNS {
        // The real stream and sink are from a split TCP connection,
        // but that doesn't change how the state machine behaves.
        let (mut peer_tx, peer_rx) = mpsc::channel(1);

        let (
            connection,
            _client_tx,
            mut inbound_service,
            mut peer_outbound_messages,
            shared_error_slot,
        ) = new_test_connection();

        // The connection hasn't run so it must not have errors
        let error = shared_error_slot.try_get_error();
        assert!(
            error.is_none(),
            "unexpected error before starting the connection event loop: {error:?}",
        );

        // Start the connection run loop future in a spawned task
        let connection_handle = tokio::spawn(connection.run(peer_rx));
        tokio::time::sleep(Duration::from_millis(1)).await;

        // The connection hasn't received any messages, so it must not have errors
        let error = shared_error_slot.try_get_error();
        assert!(
            error.is_none(),
            "unexpected error before sending messages to the connection event loop: {error:?}",
        );

        // Simulate an overloaded connection error in response to an inbound request.
        let inbound_req = Message::GetAddr;
        peer_tx
            .send(Ok(inbound_req))
            .await
            .expect("send to channel always succeeds");
        tokio::time::sleep(Duration::from_millis(1)).await;

        // The connection hasn't got a response, so it must not have errors
        let error = shared_error_slot.try_get_error();
        assert!(
            error.is_none(),
            "unexpected error before sending responses to the connection event loop: {error:?}",
        );

        inbound_service
            .expect_request(Request::Peers)
            .await
            .respond_error(Overloaded::new().into());
        tokio::time::sleep(Duration::from_millis(1)).await;

        let outbound_result = peer_outbound_messages.try_recv();
        assert!(
            outbound_result.is_err(),
            "unexpected outbound message after Overloaded error:\n\
             {outbound_result:?}\n\
             note: Err(TryRecvError::Empty) means no messages, Err(TryRecvError::Closed) means the channel is closed"
        );

        let error = shared_error_slot.try_get_error();
        if error.is_some() {
            connection_closes += 1;
        } else {
            connection_continues += 1;
        }

        // We need to terminate the spawned task
        connection_handle.abort();
    }

    assert!(
        connection_closes > 0,
        "some overloaded connections must be closed at random"
    );
    assert!(
        connection_continues > 0,
        "some overloaded errors must be ignored at random"
    );
}

#[tokio::test]
async fn connection_ping_pong_round_trip() {
    let _init_guard = zebra_test::init();

    // The real stream and sink are from a split TCP connection,
    // but that doesn't change how the state machine behaves.
    let (peer_tx, peer_rx) = mpsc::channel(1);

    let (
        connection,
        mut client_tx,
        _inbound_service,
        mut peer_outbound_messages,
        _shared_error_slot,
    ) = new_test_connection();

    let connection = tokio::spawn(connection.run(peer_rx));

    // === Client sends Ping request ===
    let (response_tx, response_rx) = oneshot::channel();
    let nonce = Nonce::default();

    client_tx
        .send(ClientRequest {
            request: Request::Ping(nonce),
            tx: response_tx,
            span: Span::none(),
        })
        .await
        .expect("send to connection should succeed");

    // === Peer receives Ping message ===
    let outbound_msg = peer_outbound_messages
        .next()
        .await
        .expect("expected outbound Ping message");

    let ping_nonce = match outbound_msg {
        Message::Ping(nonce) => nonce,
        msg => panic!("expected Ping message, but got: {msg:?}"),
    };

    assert_eq!(
        nonce, ping_nonce,
        "Ping nonce in request must match message sent to peer"
    );

    // === Peer sends matching Pong ===
    let pong_rtt = Duration::from_millis(42);
    tokio::time::sleep(pong_rtt).await;

    peer_tx
        .clone()
        .send(Ok(Message::Pong(ping_nonce)))
        .await
        .expect("sending Pong to connection should succeed");

    // === Client receives Pong response and verifies RTT ===
    match response_rx.await.expect("response channel must succeed") {
        Ok(Response::Pong(rtt)) => {
            assert!(
                rtt >= pong_rtt,
                "measured RTT {rtt:?} must be >= simulated RTT {pong_rtt:?}"
            );
        }
        Ok(resp) => panic!("unexpected response: {resp:?}"),
        Err(err) => panic!("unexpected error: {err:?}"),
    }

    drop(peer_tx);
    let _ = connection.await;
}

/// Test that `FindBlocks` responses keep at most the first 500 block hashes.
#[test]
fn find_blocks_response_hash_limit() {
    let _init_guard = zebra_test::init();

    let hashes: Vec<block::Hash> = (0..501u32)
        .map(|i| {
            let mut hash = [0; 32];
            hash[..4].copy_from_slice(&i.to_le_bytes());
            block::Hash(hash)
        })
        .collect();

    for len in [500, 501] {
        let mut handler = Handler::FindBlocks;
        let items = hashes[..len]
            .iter()
            .copied()
            .map(InventoryHash::Block)
            .collect();

        let ignored = handler.process_message(Message::Inv(items), &mut Vec::new(), None);
        assert!(
            ignored.is_none(),
            "response must not be handled as a request"
        );

        match handler {
            Handler::Finished(Ok(Response::BlockHashes(response))) => {
                assert_eq!(response, hashes[..500], "must keep the first 500 hashes")
            }
            handler => panic!("unexpected handler state for {len} hashes: {handler:?}"),
        }
    }
}

/// Test that a `notfound` for a cancelled request doesn't end a later request for other inventory.
#[tokio::test]
async fn connection_ignores_notfound_for_cancelled_requests() {
    let _init_guard = zebra_test::init();

    let blocks: Vec<Arc<Block>> = [
        zebra_test::vectors::BLOCK_MAINNET_1_BYTES.as_slice(),
        zebra_test::vectors::BLOCK_MAINNET_2_BYTES.as_slice(),
    ]
    .into_iter()
    .map(|bytes| {
        bytes
            .zcash_deserialize_into()
            .expect("block vectors are valid")
    })
    .collect();
    let transactions: Vec<UnminedTx> = blocks
        .iter()
        .map(|block| UnminedTx::from(&block.transactions[0]))
        .collect();
    let block_request = |block: &Arc<Block>| Request::BlocksByHash(HashSet::from([block.hash()]));
    let transaction_request = |tx: &UnminedTx| Request::TransactionsById(HashSet::from([tx.id]));

    // A cancelled transaction request, then a block request.
    let response = cancelled_notfound_then_response(
        transaction_request(&transactions[0]),
        transactions[0].id.into(),
        block_request(&blocks[1]),
        Message::Block(blocks[1].clone()),
    )
    .await;
    assert_eq!(
        response,
        Response::Blocks(vec![InventoryResponse::Available((
            blocks[1].clone(),
            None
        ))])
    );

    // A cancelled block request, then a transaction request.
    let response = cancelled_notfound_then_response(
        block_request(&blocks[0]),
        blocks[0].hash().into(),
        transaction_request(&transactions[1]),
        Message::Tx(transactions[1].clone()),
    )
    .await;
    assert_eq!(
        response,
        Response::Transactions(vec![InventoryResponse::Available((
            transactions[1].clone(),
            None
        ))])
    );

    // A cancelled block request, then a request for a different block.
    let response = cancelled_notfound_then_response(
        block_request(&blocks[0]),
        blocks[0].hash().into(),
        block_request(&blocks[1]),
        Message::Block(blocks[1].clone()),
    )
    .await;
    assert_eq!(
        response,
        Response::Blocks(vec![InventoryResponse::Available((
            blocks[1].clone(),
            None
        ))])
    );
}

/// Cancels `cancelled`, sends `request`, then delivers the peer's `notfound` for `missing` from
/// the cancelled request before `reply`. Returns the response to `request`.
async fn cancelled_notfound_then_response(
    cancelled: Request,
    missing: InventoryHash,
    request: Request,
    reply: Message,
) -> Response {
    let (mut peer_tx, peer_rx) = mpsc::channel(1);
    let (connection, mut client_tx, mut inbound_service, mut peer_outbound_messages, error_slot) =
        new_test_connection();
    let connection = tokio::spawn(connection.run(peer_rx));

    let mut response_rx = None;
    for request in [cancelled, request] {
        // Dropping the previous receiver cancels its request.
        drop(response_rx.take());
        let (tx, rx) = oneshot::channel();
        client_tx
            .send(ClientRequest {
                request,
                tx,
                span: Span::none(),
            })
            .await
            .expect("connection accepts requests");
        assert!(matches!(
            peer_outbound_messages.next().await,
            Some(Message::GetData(_))
        ));
        response_rx = Some(rx);
    }

    for message in [Message::NotFound(vec![missing]), reply] {
        peer_tx
            .send(Ok(message))
            .await
            .expect("connection is running");
    }
    let response = response_rx
        .expect("the loop sends the request")
        .await
        .expect("connection responds")
        .expect("the notfound for the cancelled request is ignored");

    assert!(error_slot.try_get_error().is_none());
    inbound_service.expect_no_requests().await;

    drop(peer_tx);
    let _ = connection.await;
    response
}

/// Unrequested and duplicate transactions use the unsolicited path without ending a download.
#[tokio::test(start_paused = true)]
async fn unsolicited_transactions_leave_download_pending() {
    let _init_guard = zebra_test::init();
    tokio::time::timeout(Duration::from_secs(5), async {
        let transactions: Vec<UnminedTx> = [
            zebra_test::vectors::BLOCK_MAINNET_1_BYTES.as_slice(),
            zebra_test::vectors::BLOCK_MAINNET_2_BYTES.as_slice(),
            zebra_test::vectors::BLOCK_MAINNET_3_BYTES.as_slice(),
        ]
        .into_iter()
        .map(|bytes| {
            let block: Block = bytes
                .zcash_deserialize_into()
                .expect("block vectors are valid");
            UnminedTx::from(&block.transactions[0])
        })
        .collect();
        let (connection, mut client_tx, mut inbound_service, mut outbound, error_slot) =
            new_test_connection();
        let (mut peer_tx, peer_rx) = mpsc::channel(1);
        let connection_task = tokio::spawn(connection.run(peer_rx));
        let (response_tx, mut response_rx) = oneshot::channel();
        client_tx
            .send(ClientRequest {
                request: Request::TransactionsById(HashSet::from([
                    transactions[0].id,
                    transactions[1].id,
                ])),
                tx: response_tx,
                span: Span::none(),
            })
            .await
            .unwrap();
        assert!(matches!(outbound.next().await, Some(Message::GetData(_))));

        // Check an unrelated transaction before any response, then a duplicate and another
        // unrelated transaction after the first requested transaction.
        for (index, transaction) in [&transactions[2], &transactions[0], &transactions[2]]
            .into_iter()
            .enumerate()
        {
            peer_tx
                .send(Ok(Message::Tx(transaction.clone())))
                .await
                .unwrap();
            inbound_service
                .expect_request(Request::PushTransaction(transaction.clone(), None))
                .await
                .respond(Response::Nil);
            assert!(
                tokio::time::timeout(Duration::from_millis(1), &mut response_rx)
                    .await
                    .is_err(),
                "unsolicited transactions must leave the download pending",
            );
            if index == 0 {
                peer_tx
                    .send(Ok(Message::Tx(transactions[0].clone())))
                    .await
                    .unwrap();
            }
        }
        peer_tx
            .send(Ok(Message::Tx(transactions[1].clone())))
            .await
            .unwrap();
        assert_eq!(
            response_rx.await.unwrap().unwrap(),
            Response::Transactions(
                transactions[..2]
                    .iter()
                    .cloned()
                    .map(|tx| InventoryResponse::Available((tx, None)))
                    .collect(),
            ),
        );
        assert!(error_slot.try_get_error().is_none());
        connection_task.abort();
        assert!(connection_task.await.unwrap_err().is_cancelled());
    })
    .await
    .expect("the requested transactions must complete the download");
}

/// Only IDs explicitly named on the wire may affect missing-inventory routing.
#[tokio::test(flavor = "multi_thread")]
async fn synthesized_missing_inventory_is_not_registered() {
    use tokio::sync::broadcast;
    use tokio_util::codec::Framed;
    use tower::{Service, ServiceExt};
    use zebra_chain::{
        parameters::Network,
        transaction::{self, UnminedTxId},
    };

    use crate::{
        peer::{ConnectedAddr, Handshake, HandshakeRequest},
        peer_set::{ActiveConnectionCounter, InventoryChange},
        protocol::external::Codec,
        types::PeerServices,
    };

    let _init_guard = zebra_test::init();
    tokio::time::timeout(Duration::from_secs(10), async {
        let network = Network::Mainnet;
        let addr = "127.0.0.1:8233".parse().unwrap();
        let (inv_collector, mut inv_receiver) = broadcast::channel(16);
        let handshake = Handshake::builder()
            .with_config(crate::Config {
                network: network.clone(),
                ..Default::default()
            })
            .with_inbound_service(tower::service_fn(|_| async {
                Ok::<_, crate::BoxError>(Response::Nil)
            }))
            .with_inventory_collector(inv_collector)
            .finish()
            .expect("the mandatory handshake configuration is supplied");
        let (local_stream, remote_stream) = tokio::io::duplex(65536);
        let mut remote = Framed::new(
            remote_stream,
            Codec::builder().for_network(&network).finish(),
        );
        let (client, ()) = tokio::join!(
            handshake.oneshot(HandshakeRequest {
                data_stream: local_stream,
                connected_addr: ConnectedAddr::new_outbound_direct(addr),
                connection_tracker: ActiveConnectionCounter::new_counter().track_connection(),
            }),
            async {
                let Some(Ok(Message::Version(mut version))) = remote.next().await else {
                    panic!("the local peer starts with a version message");
                };
                version.nonce.0 ^= 1;
                version.services = PeerServices::NODE_NETWORK;
                remote.send(Message::Version(version)).await.unwrap();
                remote.send(Message::Verack).await.unwrap();
                assert_eq!(remote.next().await.unwrap().unwrap(), Message::Verack);
            },
        );
        let mut client = client.expect("the remote peer completes the handshake");
        remote.codec_mut().reconfigure_full_body_len();

        let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
            .zcash_deserialize_into()
            .expect("the block vector is valid");
        let tx = UnminedTx::from(&block.transactions[0]);
        for (available, ids) in [
            (
                Message::Block(block.clone()),
                [
                    InventoryHash::Block(block.hash()),
                    InventoryHash::Block(block::Hash([2; 32])),
                    InventoryHash::Block(block::Hash([3; 32])),
                ],
            ),
            (
                Message::Tx(tx.clone()),
                [
                    tx.id.into(),
                    UnminedTxId::Legacy(transaction::Hash([2; 32])).into(),
                    UnminedTxId::Legacy(transaction::Hash([3; 32])).into(),
                ],
            ),
        ] {
            for partial in [false, true] {
                let requested = if partial { &ids[..] } else { &ids[1..] };
                let request = match &available {
                    Message::Block(_) => Request::BlocksByHash(
                        requested
                            .iter()
                            .map(|id| id.block_hash().unwrap())
                            .collect(),
                    ),
                    Message::Tx(_) => Request::TransactionsById(
                        requested
                            .iter()
                            .map(|id| id.unmined_tx_id().unwrap())
                            .collect(),
                    ),
                    _ => unreachable!("the cases only contain blocks or transactions"),
                };
                let response = client.ready().await.unwrap().call(request);
                assert!(matches!(
                    remote.next().await.unwrap().unwrap(),
                    Message::GetData(_)
                ));
                if partial {
                    remote.send(available.clone()).await.unwrap();
                }
                remote.send(Message::NotFound(vec![ids[1]])).await.unwrap();
                let response = response.await;
                if partial {
                    let missing = match response.unwrap() {
                        Response::Blocks(items) => {
                            items.iter().filter_map(|item| item.missing()).count()
                        }
                        Response::Transactions(items) => {
                            items.iter().filter_map(|item| item.missing()).count()
                        }
                        response => panic!("unexpected inventory response: {response:?}"),
                    };
                    assert_eq!(
                        missing, 2,
                        "the response synthesizes the unreported missing ID"
                    );
                } else {
                    assert!(response
                        .unwrap_err()
                        .inner_debug()
                        .contains("NotFoundResponse"));
                }
                assert_eq!(
                    inv_receiver.try_recv().unwrap(),
                    InventoryChange::new_missing(ids[1], addr),
                );
                assert_eq!(
                    inv_receiver.try_recv(),
                    Err(broadcast::error::TryRecvError::Empty),
                    "synthesized missing IDs must not be registered",
                );
            }
        }
    })
    .await
    .expect("the wire inventory responses must complete promptly");
}

/// Creates a new [`Connection`] instance for unit tests.
fn new_test_connection() -> (
    Connection<
        MockService<Request, Response, PanicAssertion>,
        SinkMapErr<mpsc::Sender<Message>, fn(mpsc::SendError) -> SerializationError>,
    >,
    mpsc::Sender<ClientRequest>,
    MockService<Request, Response, PanicAssertion>,
    mpsc::Receiver<Message>,
    ErrorSlot,
) {
    super::new_test_connection()
}

/// The number of buffered messages in the peer message flood tests.
const FLOOD_MESSAGE_COUNT: usize = 10_000;

/// The most messages a connection can handle before another task on its worker gets to run.
///
/// This is well above tokio's cooperative budget, and well below [`FLOOD_MESSAGE_COUNT`].
const FLOOD_MAX_MESSAGES_BEFORE_YIELD: usize = 1_000;

/// Returns a peer message stream that has [`FLOOD_MESSAGE_COUNT`] no-reply messages ready at once
/// and then stays open, and a counter of the messages the connection has taken from it.
///
/// The real stream behaves the same way while its read buffer holds whole messages.
fn peer_message_flood() -> (
    impl futures::Stream<Item = Result<Message, SerializationError>> + Unpin,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    let taken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = taken.clone();

    let flood = futures::stream::iter(0..FLOOD_MESSAGE_COUNT)
        .map(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            // A pong that doesn't match the nonce of any ping is ignored without a reply.
            Ok(Message::Pong(Nonce(u64::MAX)))
        })
        .chain(futures::stream::pending());

    (flood, taken)
}

/// Spawns a task that records how many flood messages the connection took before the task
/// first ran. Spawn it after the connection's task is scheduled, so the connection runs first.
fn spawn_flood_observer(
    taken: &Arc<std::sync::atomic::AtomicUsize>,
) -> tokio::task::JoinHandle<usize> {
    let taken = taken.clone();
    tokio::spawn(async move { taken.load(Ordering::SeqCst) })
}

/// Waits until the connection has taken every flood message.
///
/// Panics if it doesn't within a bound, so a connection that stops early fails the test
/// instead of hanging it.
async fn wait_for_flood_handled(taken: &Arc<std::sync::atomic::AtomicUsize>) {
    let all_taken = async {
        while taken.load(Ordering::SeqCst) < FLOOD_MESSAGE_COUNT {
            tokio::task::yield_now().await;
        }
    };

    tokio::time::timeout(Duration::from_secs(10), all_taken)
        .await
        .unwrap_or_else(|_| {
            panic!(
                "connection only took {} of {FLOOD_MESSAGE_COUNT} messages",
                taken.load(Ordering::SeqCst),
            )
        });
}

/// A peer that floods an idle connection with no-reply messages must not stop other tasks on
/// the same runtime worker from running.
#[tokio::test]
async fn connection_yields_during_no_reply_message_flood() {
    let _init_guard = zebra_test::init();

    let (peer_rx, taken) = peer_message_flood();
    let (connection, _client_tx, mut inbound_service, _peer_outbound_messages, shared_error_slot) =
        new_test_connection();

    // This test's runtime has a single worker, and runs spawned tasks in spawn order.
    let connection_join_handle = tokio::spawn(connection.run(peer_rx));
    let taken_before_observer = spawn_flood_observer(&taken)
        .await
        .expect("observer task does not panic");

    assert!(
        taken_before_observer <= FLOOD_MAX_MESSAGES_BEFORE_YIELD,
        "connection handled {taken_before_observer} messages without yielding",
    );

    // The yields only change scheduling: every message is still handled, and ignored.
    wait_for_flood_handled(&taken).await;
    inbound_service.expect_no_requests().await;
    let error = shared_error_slot.try_get_error();
    assert!(error.is_none(), "unexpected error: {error:?}");

    connection_join_handle.abort();
}

/// A peer that floods a connection with no-reply messages while Zebra is waiting for its
/// response must not stop other tasks on the same runtime worker from running.
#[tokio::test]
async fn connection_yields_during_no_reply_message_flood_awaiting_response() {
    let _init_guard = zebra_test::init();

    let (peer_rx, taken) = peer_message_flood();
    let (
        connection,
        mut client_tx,
        mut inbound_service,
        mut peer_outbound_messages,
        shared_error_slot,
    ) = new_test_connection();

    // Hold the flood back until the connection is waiting for a response.
    let (flood_gate_tx, flood_gate_rx) = oneshot::channel::<()>();
    let peer_rx = Box::pin(flood_gate_rx.map(move |_| peer_rx).flatten_stream());

    // This test's runtime has a single worker, and runs woken tasks in wake order.
    let connection_join_handle = tokio::spawn(connection.run(peer_rx));

    let (response_tx, mut response_rx) = oneshot::channel();
    client_tx
        .send(ClientRequest {
            request: Request::Ping(Nonce(1)),
            tx: response_tx,
            span: Span::none(),
        })
        .await
        .expect("internal request channel is valid");
    assert_eq!(
        peer_outbound_messages.next().await,
        Some(Message::Ping(Nonce(1))),
    );

    // Wake the connection before spawning the observer, so the connection's task runs first.
    flood_gate_tx
        .send(())
        .expect("connection holds the peer message stream");
    let taken_before_observer = spawn_flood_observer(&taken)
        .await
        .expect("observer task does not panic");

    assert!(
        taken_before_observer <= FLOOD_MAX_MESSAGES_BEFORE_YIELD,
        "connection handled {taken_before_observer} messages without yielding",
    );

    wait_for_flood_handled(&taken).await;
    inbound_service.expect_no_requests().await;
    let error = shared_error_slot.try_get_error();
    assert!(error.is_none(), "unexpected error: {error:?}");
    assert!(
        matches!(response_rx.try_recv(), Ok(None)),
        "pongs with the wrong nonce must not answer the ping",
    );

    connection_join_handle.abort();
}

/// At `activation_height - 1`, the mempool resets for the upcoming network upgrade while
/// pre-upgrade peers remain connected. Connections to peers below the next block's minimum
/// protocol version (or below the transaction format's minimum version) must not receive
/// next-upgrade transaction advertisements or raw V7 transactions.
#[tokio::test(start_paused = true)]
async fn connection_skips_next_upgrade_transactions_for_obsolete_peer() {
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

    use chrono::Utc;
    use zebra_chain::{
        chain_tip::mock::MockChainTipSender,
        parameters::{Network, NetworkUpgrade},
    };

    use crate::{
        constants::CURRENT_NETWORK_PROTOCOL_VERSION,
        peer::{ConnectedAddr, ConnectionInfo, MinimumPeerVersion},
        peer_set::ActiveConnectionCounter,
        protocol::{
            external::{types::Version, AddrInVersion},
            types::PeerServices,
        },
        VersionMessage,
    };

    let _init_guard = zebra_test::init();

    let testnet = Network::new_default_testnet();
    let nu8_activation = NetworkUpgrade::Nu8
        .activation_height(&testnet)
        .expect("public Testnet schedules NU8");
    let before_nu8 = nu8_activation
        .previous()
        .expect("NU8 activation is above genesis");
    let two_before_nu8 = before_nu8
        .previous()
        .expect("NU8 activation is at least two blocks above genesis");

    let pre_nu8_version = Version(170_180);
    let nu8_version = Version(170_200);

    let v7_tx = UnminedTx::from(Arc::new(
        transaction::Transaction::smallest_v7_coinbase(&testnet, nu8_activation)
            .expect("smallest V7 coinbase is valid"),
    ));
    assert!(matches!(v7_tx.id, transaction::UnminedTxId::Witnessed(_)));

    let legacy_block: Block = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into()
        .expect("block vector is valid");
    let pre_nu8_tx = UnminedTx::from(&legacy_block.transactions[0]);

    let spawn_connection = |remote_version: Version, initial_tip: block::Height| {
        let (peer_inbound_tx, peer_inbound_rx) = mpsc::channel(4);
        let (peer_outbound_tx, peer_outbound_rx) = mpsc::channel(4);
        let error_converter: fn(mpsc::SendError) -> SerializationError = |_| {
            std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "peer outbound message stream was closed",
            )
            .into()
        };
        let peer_sink = peer_outbound_tx.sink_map_err(error_converter);

        let inbound_service: MockService<Request, Response, PanicAssertion> =
            MockService::build().finish();
        let (client_tx, client_rx) = mpsc::channel(1);
        let (_block_advert_tx, block_advert_rx) = tokio::sync::mpsc::channel(4);
        let error_slot = ErrorSlot::default();
        let (minimum_version, best_tip): (_, MockChainTipSender) =
            MinimumPeerVersion::with_mock_chain_tip(&testnet);
        best_tip.send_best_tip_height(Some(initial_tip));

        let addr: SocketAddr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8233).into();
        let services = PeerServices::NODE_NETWORK;
        let remote = VersionMessage {
            version: remote_version,
            services,
            timestamp: Utc::now(),
            address_recv: AddrInVersion::new(addr, services),
            address_from: AddrInVersion::new(addr, services),
            nonce: Nonce::default(),
            user_agent: "upgrade boundary test".to_string(),
            start_height: initial_tip,
            relay: true,
        };
        let connection_info = ConnectionInfo {
            connected_addr: ConnectedAddr::Isolated,
            remote,
            negotiated_version: std::cmp::min(remote_version, CURRENT_NETWORK_PROTOCOL_VERSION),
            early_block_relay: false,
        };

        let connection = Connection::new(
            inbound_service.clone(),
            (
                client_rx,
                block_advert_rx,
                minimum_version,
                tokio::sync::watch::channel(crate::BanList::default()).1,
            ),
            error_slot.clone(),
            peer_sink,
            ActiveConnectionCounter::new_counter().track_connection(),
            Arc::new(connection_info),
            Vec::new(),
        );
        let task = tokio::spawn(connection.run(peer_inbound_rx));

        (
            task,
            client_tx,
            peer_inbound_tx,
            peer_outbound_rx,
            inbound_service,
            error_slot,
            best_tip,
        )
    };

    // 1. Pre-NU8 peer (170180) at tip = NU8 - 1 must stay connected, receive no unsolicited V7
    //    `inv` or `tx`, receive an empty `inv` on `mempool`, and receive `notfound` on `getdata`.
    let (
        old_task,
        mut old_client_tx,
        mut old_peer_in,
        mut old_outbound,
        mut old_inbound_svc,
        old_errors,
        old_tip,
    ) = spawn_connection(pre_nu8_version, before_nu8);

    for request in [
        Request::AdvertiseTransactionIds(HashSet::from([v7_tx.id]), None),
        Request::PushTransaction(v7_tx.clone(), None),
    ] {
        let (tx, rx) = oneshot::channel();
        old_client_tx
            .send(ClientRequest {
                request,
                tx,
                span: Span::none(),
            })
            .await
            .unwrap();
        assert_eq!(rx.await.unwrap().unwrap(), Response::Nil);
        assert_eq!(old_outbound.next().now_or_never(), None);
        assert!(old_errors.try_get_error().is_none());
    }

    old_peer_in.send(Ok(Message::Mempool)).await.unwrap();
    old_inbound_svc
        .expect_request(Request::MempoolTransactionIds)
        .await
        .respond(Response::TransactionIds(vec![v7_tx.id]));
    assert_eq!(old_outbound.next().await, Some(Message::Inv(Vec::new())));

    old_peer_in
        .send(Ok(Message::GetData(vec![v7_tx.id.into()])))
        .await
        .unwrap();
    old_inbound_svc
        .expect_request(Request::TransactionsById(HashSet::from([v7_tx.id])))
        .await
        .respond(Response::Transactions(vec![InventoryResponse::Available(
            (v7_tx.clone(), None),
        )]));
    assert_eq!(
        old_outbound.next().await,
        Some(Message::NotFound(vec![v7_tx.id.into()])),
    );
    assert!(old_errors.try_get_error().is_none());

    // Even two blocks before NU8 (when next_block() still allows 170180), a pre-NU8 peer can still
    // receive pre-NU8 transactions while V7 transactions remain withheld as `notfound`.
    old_tip.send_best_tip_height(Some(two_before_nu8));
    old_peer_in
        .send(Ok(Message::GetData(vec![
            pre_nu8_tx.id.into(),
            v7_tx.id.into(),
        ])))
        .await
        .unwrap();
    old_inbound_svc
        .expect_request(Request::TransactionsById(HashSet::from([
            pre_nu8_tx.id,
            v7_tx.id,
        ])))
        .await
        .respond(Response::Transactions(vec![
            InventoryResponse::Available((pre_nu8_tx.clone(), None)),
            InventoryResponse::Available((v7_tx.clone(), None)),
        ]));
    assert_eq!(old_outbound.next().await, Some(Message::Tx(pre_nu8_tx)),);
    assert_eq!(
        old_outbound.next().await,
        Some(Message::NotFound(vec![v7_tx.id.into()])),
    );
    old_task.abort();

    // 2. NU8 peer (170200) at tip = NU8 - 1 still receives V7 `inv` and `tx` messages normally.
    let (
        new_task,
        mut new_client_tx,
        mut new_peer_in,
        mut new_outbound,
        mut new_inbound_svc,
        new_errors,
        _new_tip,
    ) = spawn_connection(nu8_version, before_nu8);

    let (tx, rx) = oneshot::channel();
    new_client_tx
        .send(ClientRequest {
            request: Request::AdvertiseTransactionIds(HashSet::from([v7_tx.id]), None),
            tx,
            span: Span::none(),
        })
        .await
        .unwrap();
    assert_eq!(
        new_outbound.next().await,
        Some(Message::Inv(vec![v7_tx.id.into()])),
    );
    assert_eq!(rx.await.unwrap().unwrap(), Response::Nil);

    let (tx, rx) = oneshot::channel();
    new_client_tx
        .send(ClientRequest {
            request: Request::PushTransaction(v7_tx.clone(), None),
            tx,
            span: Span::none(),
        })
        .await
        .unwrap();
    assert_eq!(new_outbound.next().await, Some(Message::Tx(v7_tx.clone())),);
    assert_eq!(rx.await.unwrap().unwrap(), Response::Nil);

    new_peer_in.send(Ok(Message::Mempool)).await.unwrap();
    new_inbound_svc
        .expect_request(Request::MempoolTransactionIds)
        .await
        .respond(Response::TransactionIds(vec![v7_tx.id]));
    assert_eq!(
        new_outbound.next().await,
        Some(Message::Inv(vec![v7_tx.id.into()])),
    );

    new_peer_in
        .send(Ok(Message::GetData(vec![v7_tx.id.into()])))
        .await
        .unwrap();
    new_inbound_svc
        .expect_request(Request::TransactionsById(HashSet::from([v7_tx.id])))
        .await
        .respond(Response::Transactions(vec![InventoryResponse::Available(
            (v7_tx.clone(), None),
        )]));
    assert_eq!(new_outbound.next().await, Some(Message::Tx(v7_tx)));
    assert!(new_errors.try_get_error().is_none());
    new_task.abort();
}
