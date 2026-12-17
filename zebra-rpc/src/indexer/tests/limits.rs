//! Regression tests for indexer gRPC decoding, connection, concurrent stream, and subscription
//! limits.

use std::{
    collections::HashSet,
    future::Future,
    net::{Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll},
    time::Duration,
};

use futures::{future::try_join_all, StreamExt as _};
use prost::Message;
use tokio::{
    io::AsyncReadExt as _,
    net::TcpStream,
    sync::{Barrier, Semaphore},
    task::JoinHandle,
};
use tonic::{
    transport::{Channel, Endpoint},
    Code, Status,
};
use tower::{BoxError, Service};
use zebra_chain::{
    block::{self, Block, SerializedBlock},
    chain_tip::mock::{MockChainTip, MockChainTipSender},
    serialization::{BytesInDisplayOrder, ZcashDeserializeInto},
};
use zebra_node_services::mempool::MempoolTxSubscriber;
use zebra_state::{
    NonFinalizedBlocksListener, ReadRequest, ReadResponse, ReadState,
    MAX_NON_FINALIZED_CHAIN_FORKS_TEST_NETWORKS,
};
use zebra_test::mock_service::{MockService, PanicAssertion};

use crate::indexer::{
    self,
    indexer_client::IndexerClient,
    methods::{MAX_BLOCK_RANGE_STREAMS, MAX_BLOCK_RANGE_STREAMS_PER_CONNECTION},
    server::{
        ServerLimits, MAX_ACTIVE_SUBSCRIPTIONS, MAX_CONCURRENT_STREAMS, MAX_DECODING_MESSAGE_SIZE,
    },
    BlockHashAndHeight, BlockRangeRequest, BlockRequest, Empty, MempoolChangeMessage,
    NonFinalizedStateChangeRequest,
};

type MockReadState = MockService<ReadRequest, ReadResponse, PanicAssertion, BoxError>;

struct TestServer {
    _server_task: JoinHandle<Result<(), BoxError>>,
    client: IndexerClient<tonic::transport::Channel>,
    endpoint: Endpoint,
    mock_read_service: MockReadState,
    _chain_tip_sender: MockChainTipSender,
}

/// A `ReadState` service that holds concurrent `GetBlock` calls at a barrier so the test proves
/// all calls are in-flight simultaneously over one HTTP/2 connection.
#[derive(Clone)]
struct BarrierReadState {
    barrier: Arc<Barrier>,
    block: Arc<Block>,
}

impl Service<ReadRequest> for BarrierReadState {
    type Response = ReadResponse;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: ReadRequest) -> Self::Future {
        let barrier = self.barrier.clone();
        let block = self.block.clone();
        Box::pin(async move {
            match request {
                ReadRequest::RawBlock(_) => {
                    barrier.wait().await;
                    Ok(ReadResponse::RawBlock(Some(SerializedBlock::from(&*block))))
                }
                other => panic!("unexpected ReadRequest in BarrierReadState: {other:?}"),
            }
        })
    }
}

/// A `ReadState` service that counts the `GetBlock` calls reaching it and holds each one until
/// the test adds a permit to `gate`.
#[derive(Clone)]
struct GatedReadState {
    entered: Arc<AtomicUsize>,
    gate: Arc<Semaphore>,
    block: Arc<Block>,
}

impl Service<ReadRequest> for GatedReadState {
    type Response = ReadResponse;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: ReadRequest) -> Self::Future {
        let entered = self.entered.clone();
        let gate = self.gate.clone();
        let block = self.block.clone();
        Box::pin(async move {
            match request {
                ReadRequest::RawBlock(_) => {
                    entered.fetch_add(1, Ordering::SeqCst);
                    gate.acquire()
                        .await
                        .expect("the test never closes the gate")
                        .forget();
                    Ok(ReadResponse::RawBlock(Some(SerializedBlock::from(&*block))))
                }
                other => panic!("unexpected ReadRequest in GatedReadState: {other:?}"),
            }
        })
    }
}

/// Waits up to 5 seconds for `condition` to hold.
async fn wait_for(condition: impl Fn() -> bool) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok()
}

async fn start_test_server_with_read_state<S>(
    read_state: S,
) -> (
    JoinHandle<Result<(), BoxError>>,
    Endpoint,
    MockChainTipSender,
)
where
    S: ReadState,
{
    let (chain_tip, chain_tip_sender) = MockChainTip::new();
    let (mempool_tx_sender, _) = tokio::sync::broadcast::channel(1);
    let mempool_subscriber = MempoolTxSubscriber::new(mempool_tx_sender);

    let (server_task, listen_addr) = indexer::server::init(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        read_state,
        chain_tip,
        mempool_subscriber,
    )
    .await
    .expect("indexer gRPC test server binds to ephemeral loopback port");

    let endpoint = Endpoint::new(format!("http://{listen_addr}"))
        .expect("loopback endpoint URI is valid")
        .timeout(Duration::from_secs(5));
    (server_task, endpoint, chain_tip_sender)
}

async fn start_test_server() -> TestServer {
    let mock_read_service = MockService::build()
        .with_max_request_delay(Duration::from_secs(5))
        .for_unit_tests();
    let (server_task, endpoint, chain_tip_sender) =
        start_test_server_with_read_state(mock_read_service.clone()).await;
    let client = IndexerClient::connect(endpoint.clone())
        .await
        .expect("client connects to bound indexer gRPC test server");

    TestServer {
        _server_task: server_task,
        client,
        endpoint,
        mock_read_service,
        _chain_tip_sender: chain_tip_sender,
    }
}

#[tokio::test]
async fn oversized_requests_are_rejected_before_decoding() {
    let mut server = start_test_server().await;

    // Each empty repeated `bytes` element encodes as 2 wire bytes (tag + 0 length).
    let oversized_tips = NonFinalizedStateChangeRequest {
        chain_tip_hashes: vec![Vec::new(); MAX_DECODING_MESSAGE_SIZE / 2 + 1],
    };
    assert!(oversized_tips.encoded_len() > MAX_DECODING_MESSAGE_SIZE);

    let status = server
        .client
        .non_finalized_state_change(tonic::Request::new(oversized_tips))
        .await
        .expect_err("oversized NonFinalizedStateChangeRequest must be rejected");
    assert_eq!(status.code(), Code::OutOfRange);

    let oversized_block = BlockRequest {
        hash_or_height: vec![0u8; MAX_DECODING_MESSAGE_SIZE],
    };
    assert!(oversized_block.encoded_len() > MAX_DECODING_MESSAGE_SIZE);

    let status = server
        .client
        .get_block(tonic::Request::new(oversized_block))
        .await
        .expect_err("oversized BlockRequest must be rejected");
    assert_eq!(status.code(), Code::OutOfRange);
}

/// Returns a `BlockRequest` whose encoded length is exactly `encoded_len` bytes.
fn block_request_with_encoded_len(encoded_len: usize) -> BlockRequest {
    let request = (0..=encoded_len)
        .rev()
        .map(|payload_len| BlockRequest {
            hash_or_height: vec![0u8; payload_len],
        })
        .find(|request| request.encoded_len() <= encoded_len)
        .expect("an empty BlockRequest encodes to fewer bytes than the limit");
    assert_eq!(request.encoded_len(), encoded_len);
    request
}

#[tokio::test]
async fn requests_at_the_decode_limit_reach_the_handler() {
    let mut server = start_test_server().await;
    let request = block_request_with_encoded_len(MAX_DECODING_MESSAGE_SIZE);

    // The malformed `hash_or_height` length proves the handler decoded the request.
    let status = server
        .client
        .get_block(request)
        .await
        .expect_err("a BlockRequest that is neither a hash nor a height is rejected");
    assert_eq!(status.code(), Code::InvalidArgument);
}

#[tokio::test]
async fn requests_one_byte_over_the_decode_limit_are_rejected() {
    let mut server = start_test_server().await;
    let request = block_request_with_encoded_len(MAX_DECODING_MESSAGE_SIZE + 1);

    let status = server
        .client
        .get_block(request)
        .await
        .expect_err("a BlockRequest over the decode limit is rejected");
    assert_eq!(status.code(), Code::OutOfRange);
}

#[tokio::test]
async fn largest_valid_non_finalized_state_change_request_is_accepted() {
    let mut server = start_test_server().await;

    let expected_tips: HashSet<block::Hash> = (0..MAX_NON_FINALIZED_CHAIN_FORKS_TEST_NETWORKS)
        .map(|i| {
            let mut bytes = [0u8; 32];
            bytes[..8].copy_from_slice(&u64::try_from(i).expect("index fits in u64").to_be_bytes());
            block::Hash::from_bytes_in_display_order(&bytes)
        })
        .collect();
    let request = NonFinalizedStateChangeRequest {
        chain_tip_hashes: expected_tips
            .iter()
            .map(|hash| hash.bytes_in_display_order().to_vec())
            .collect(),
    };
    assert!(request.encoded_len() <= MAX_DECODING_MESSAGE_SIZE);

    let mut client = server.client.clone();
    let request_task =
        tokio::spawn(async move { client.non_finalized_state_change(request).await });

    let (_tx, rx) = tokio::sync::mpsc::channel(1);
    server
        .mock_read_service
        .expect_request(ReadRequest::NonFinalizedBlocksListener {
            known_chain_tips: expected_tips,
        })
        .await
        .respond(ReadResponse::NonFinalizedBlocksListener(
            NonFinalizedBlocksListener(Arc::new(rx)),
        ));

    request_task
        .await
        .expect("request task should not panic")
        .expect("largest valid NonFinalizedStateChangeRequest should succeed");
}

#[tokio::test]
async fn more_than_twenty_concurrent_streams_succeed_on_single_connection() {
    const STREAM_COUNT: usize = 25;
    assert!(u32::try_from(STREAM_COUNT).expect("fits in u32") <= MAX_CONCURRENT_STREAMS);

    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES
        .zcash_deserialize_into()
        .expect("mainnet genesis test vector is a valid block");
    let expected_hash = block.hash().bytes_in_display_order().to_vec();
    let read_state = BarrierReadState {
        barrier: Arc::new(Barrier::new(STREAM_COUNT)),
        block,
    };
    let (_server_task, endpoint, _tip_sender) = start_test_server_with_read_state(read_state).await;
    let client = IndexerClient::connect(endpoint)
        .await
        .expect("client connects to bound indexer gRPC test server");

    // 25 simultaneous unary `GetBlock` calls on one HTTP/2 channel deadlock at the barrier
    // under the old 20-stream cap because only 20 can be in-flight at once.
    let requests = (0..STREAM_COUNT).map(|_| {
        let mut client = client.clone();
        async move {
            client
                .get_block(tonic::Request::new(BlockRequest {
                    hash_or_height: 0u32.to_be_bytes().to_vec(),
                }))
                .await
                .map(tonic::Response::into_inner)
        }
    });

    let responses = tokio::time::timeout(Duration::from_secs(5), try_join_all(requests))
        .await
        .expect("25 concurrent GetBlock calls complete together past the old 20-stream cap")
        .expect("all 25 concurrent GetBlock calls succeed");

    assert_eq!(responses.len(), STREAM_COUNT);
    assert!(responses.iter().all(|block| block.hash == expected_hash));
}

#[tokio::test]
async fn one_connection_serves_exactly_max_concurrent_streams_at_once() {
    let max_streams = usize::try_from(MAX_CONCURRENT_STREAMS).expect("fits in usize");
    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES
        .zcash_deserialize_into()
        .expect("mainnet genesis test vector is a valid block");
    let read_state = GatedReadState {
        entered: Arc::new(AtomicUsize::new(0)),
        gate: Arc::new(Semaphore::new(0)),
        block,
    };
    let entered = read_state.entered.clone();
    let gate = read_state.gate.clone();
    let (_server_task, endpoint, _tip_sender) = start_test_server_with_read_state(read_state).await;
    let mut client = IndexerClient::connect(endpoint)
        .await
        .expect("client connects to bound indexer gRPC test server");
    let request = || BlockRequest {
        hash_or_height: 0u32.to_be_bytes().to_vec(),
    };

    // Complete one call first, so the client has the server's HTTP/2 SETTINGS before the burst.
    gate.add_permits(1);
    client
        .get_block(request())
        .await
        .expect("the warm-up call succeeds");
    entered.store(0, Ordering::SeqCst);

    // h2 clients queue streams beyond the peer's limit until one closes, instead of sending them
    // and getting REFUSED_STREAM back.
    let calls: Vec<_> = (0..=max_streams)
        .map(|_| {
            let mut client = client.clone();
            let request = request();
            tokio::spawn(async move { client.get_block(request).await })
        })
        .collect();

    assert!(
        wait_for(|| entered.load(Ordering::SeqCst) >= max_streams).await,
        "all {max_streams} streams should reach the handler concurrently"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        entered.load(Ordering::SeqCst),
        max_streams,
        "the call beyond the stream limit must wait instead of running concurrently"
    );

    gate.add_permits(1);
    assert!(
        wait_for(|| entered.load(Ordering::SeqCst) == max_streams + 1).await,
        "the queued call should start once a stream closes"
    );

    gate.add_permits(max_streams);
    let responses = tokio::time::timeout(Duration::from_secs(5), try_join_all(calls))
        .await
        .expect("all calls finish once released")
        .expect("no call task panics");
    for response in responses {
        response.expect("every call succeeds on the same connection without a disconnect");
    }
}

/// Subscriptions that hold every subscription slot on one connection.
struct FullConnection {
    chain_tips: Vec<tonic::Streaming<BlockHashAndHeight>>,
    _mempool: tonic::Streaming<MempoolChangeMessage>,
}

/// Fills every subscription slot on `client`'s connection, mixing methods to show they share it.
async fn fill_subscription_slots(client: &IndexerClient<Channel>) -> FullConnection {
    let open_chain_tips = (0..MAX_ACTIVE_SUBSCRIPTIONS - 1).map(|_| {
        let mut client = client.clone();
        async move {
            client
                .chain_tip_change(tonic::Request::new(Empty {}))
                .await
                .map(tonic::Response::into_inner)
        }
    });
    let chain_tips = try_join_all(open_chain_tips)
        .await
        .expect("subscriptions within MAX_ACTIVE_SUBSCRIPTIONS succeed");
    let mempool = client
        .clone()
        .mempool_change(tonic::Request::new(Empty {}))
        .await
        .expect("final subscription slot succeeds")
        .into_inner();

    FullConnection {
        chain_tips,
        _mempool: mempool,
    }
}

/// Asserts that `result` failed with `code`.
fn assert_status<T: std::fmt::Debug>(result: Result<T, Status>, code: Code, context: &str) {
    assert_eq!(result.expect_err(context).code(), code, "{context}");
}

#[tokio::test]
async fn subscriptions_beyond_the_connection_limit_are_rejected() {
    let mut server = start_test_server().await;
    let _full = fill_subscription_slots(&server.client).await;

    assert_status(
        server.client.chain_tip_change(Empty {}).await,
        Code::ResourceExhausted,
        "21st chain_tip_change must be rejected",
    );
    assert_status(
        server.client.mempool_change(Empty {}).await,
        Code::ResourceExhausted,
        "21st mempool_change must be rejected",
    );
    assert_status(
        server
            .client
            .non_finalized_state_change(NonFinalizedStateChangeRequest {
                chain_tip_hashes: Vec::new(),
            })
            .await,
        Code::ResourceExhausted,
        "21st non_finalized_state_change must be rejected",
    );
    assert_status(
        server
            .client
            .non_finalized_state_change(NonFinalizedStateChangeRequest {
                chain_tip_hashes: vec![vec![0u8; 1]],
            })
            .await,
        Code::InvalidArgument,
        "malformed request still returns InvalidArgument at capacity",
    );
}

#[tokio::test]
async fn another_connection_keeps_its_own_subscription_slots() {
    let mut server = start_test_server().await;
    let _full = fill_subscription_slots(&server.client).await;

    let mut other_client = IndexerClient::connect(server.endpoint.clone())
        .await
        .expect("a second client opens its own HTTP/2 connection");
    let _other_chain_tip = other_client
        .chain_tip_change(Empty {})
        .await
        .expect("the second connection can subscribe to chain tips")
        .into_inner();

    let (_tx, rx) = tokio::sync::mpsc::channel(1);
    let subscribe = other_client.non_finalized_state_change(NonFinalizedStateChangeRequest {
        chain_tip_hashes: Vec::new(),
    });
    let respond = async {
        server
            .mock_read_service
            .expect_request(ReadRequest::NonFinalizedBlocksListener {
                known_chain_tips: HashSet::new(),
            })
            .await
            .respond(ReadResponse::NonFinalizedBlocksListener(
                NonFinalizedBlocksListener(Arc::new(rx)),
            ));
    };
    let (state_stream, ()) = tokio::join!(subscribe, respond);
    let _other_state_stream = state_stream
        .expect("the second connection can subscribe to non-finalized state")
        .into_inner();
}

#[tokio::test]
async fn dropping_a_subscription_releases_its_slot() {
    let mut server = start_test_server().await;
    let mut full = fill_subscription_slots(&server.client).await;
    assert_status(
        server.client.chain_tip_change(Empty {}).await,
        Code::ResourceExhausted,
        "a full connection rejects new subscriptions",
    );

    drop(full.chain_tips.pop());

    tokio::time::timeout(Duration::from_secs(2), async {
        while server.client.chain_tip_change(Empty {}).await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("dropping an active subscription frees a slot promptly");
}

/// Answers the finalized tip read that starts each `GetBlockRange` call.
async fn serve_finalized_tip(read_state: &mut MockReadState) {
    read_state
        .expect_request(ReadRequest::FinalizedTip)
        .await
        .respond(ReadResponse::Tip(Some((
            block::Height(0),
            block::Hash([0; 32]),
        ))));
}

/// Each connection gets its own share of the `GetBlockRange` slots, and every connection together
/// gets the server-wide limit. Cancelling a stream frees its slots once its state read is done.
#[tokio::test]
async fn block_ranges_beyond_the_connection_or_server_limit_are_rejected() {
    assert_eq!(
        (
            MAX_BLOCK_RANGE_STREAMS_PER_CONNECTION,
            MAX_BLOCK_RANGE_STREAMS
        ),
        (8, 16),
        "update these limits in indexer.proto and indexers.md too"
    );

    let mut server = start_test_server().await;
    let request = BlockRangeRequest {
        start_height: 0,
        end_height: 0,
    };

    let mut streams = Vec::new();
    for _ in 0..MAX_BLOCK_RANGE_STREAMS / MAX_BLOCK_RANGE_STREAMS_PER_CONNECTION {
        let mut client = IndexerClient::connect(server.endpoint.clone())
            .await
            .expect("client connects");
        for _ in 0..MAX_BLOCK_RANGE_STREAMS_PER_CONNECTION {
            let (stream, ()) = tokio::join!(
                client.get_block_range(request),
                serve_finalized_tip(&mut server.mock_read_service),
            );
            let stream = stream.expect("a stream within both limits").into_inner();
            // The read gets no answer yet, so the stream stays open.
            let read = server
                .mock_read_service
                .expect_request(ReadRequest::RawBlocksByHeightRange {
                    start: block::Height(0),
                    count: 1,
                })
                .await;
            streams.push((client.clone(), stream, read));
        }

        let status = client
            .get_block_range(request)
            .await
            .expect_err("a stream over the connection limit is refused");
        assert_eq!(status.code(), Code::ResourceExhausted);
        assert!(status.message().contains("connection"), "{status:?}");
    }

    let mut client = server.client.clone();
    let status = client
        .get_block_range(request)
        .await
        .expect_err("a stream over the server limit is refused");
    assert_eq!(status.code(), Code::ResourceExhausted);
    assert!(status.message().contains("server"), "{status:?}");

    // Use the cancelled stream's own connection, which was also at its limit.
    let (mut client, stream, read) = streams.pop().expect("streams were opened");
    drop(stream);
    read.respond(ReadResponse::RawBlocks(Vec::new()));
    tokio::time::timeout(Duration::from_secs(5), async {
        // Refused requests don't read the tip, so it is only read once a slot is free.
        let retry = async {
            while client.get_block_range(request).await.is_err() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::join!(retry, serve_finalized_tip(&mut server.mock_read_service));
    })
    .await
    .expect("cancelling a stream frees its slots");
}

/// Starts a server with `limits`, returning its address, an endpoint and the chain tip sender.
async fn start_limited_server<S: ReadState>(
    read_state: S,
    limits: ServerLimits,
) -> (
    JoinHandle<Result<(), BoxError>>,
    SocketAddr,
    Endpoint,
    MockChainTipSender,
) {
    let (chain_tip, chain_tip_sender) = MockChainTip::new();
    let (mempool_tx_sender, _) = tokio::sync::broadcast::channel(1);
    let (server_task, listen_addr) = indexer::server::init_with_limits(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        read_state,
        chain_tip,
        MempoolTxSubscriber::new(mempool_tx_sender),
        limits,
    )
    .await
    .expect("indexer gRPC test server binds to ephemeral loopback port");
    let endpoint = Endpoint::new(format!("http://{listen_addr}"))
        .expect("loopback endpoint URI is valid")
        .timeout(Duration::from_secs(5));
    (server_task, listen_addr, endpoint, chain_tip_sender)
}

/// Opens a connection and makes one call on it.
async fn connect_and_call(endpoint: &Endpoint) -> Result<IndexerClient<Channel>, BoxError> {
    let mut client = IndexerClient::connect(endpoint.clone()).await?;
    client.chain_tip_change(Empty {}).await?;
    Ok(client)
}

#[tokio::test]
async fn connections_beyond_the_server_limit_are_closed() {
    let limits = ServerLimits {
        max_connections: 2,
        ..ServerLimits::default()
    };
    let read_state: MockReadState = MockService::build().for_unit_tests();
    let (_server_task, _addr, endpoint, _tip_sender) =
        start_limited_server(read_state, limits).await;

    let mut clients = Vec::new();
    for _ in 0..limits.max_connections {
        let client = connect_and_call(&endpoint).await;
        clients.push(client.expect("a connection within the limit works"));
    }
    let error = connect_and_call(&endpoint)
        .await
        .expect_err("a connection over the limit is closed");
    // The connection fails, not the call: the error comes from the transport.
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error.as_ref());
    let mut refused = false;
    while let Some(error) = source {
        refused |= error.is::<tonic::transport::Error>();
        source = error.source();
    }
    assert!(refused, "the connection itself fails: {error:?}");

    drop(clients.pop());
    assert!(
        wait_for_connection(&endpoint).await,
        "closing a connection frees its slot"
    );
}

/// Waits up to 5 seconds until a new connection works.
async fn wait_for_connection(endpoint: &Endpoint) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        while connect_and_call(endpoint).await.is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .is_ok()
}

#[tokio::test]
async fn connections_that_never_start_http2_are_closed() {
    let limits = ServerLimits {
        max_connections: 1,
        handshake_timeout: Duration::from_secs(1),
        ..ServerLimits::default()
    };
    let read_state: MockReadState = MockService::build().for_unit_tests();
    let (_server_task, addr, endpoint, _tip_sender) =
        start_limited_server(read_state, limits).await;

    let mut idle = TcpStream::connect(addr)
        .await
        .expect("the server accepts TCP connections");
    // The server sends its own HTTP/2 settings first, so read until the connection ends.
    let mut received = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), idle.read_to_end(&mut received))
        .await
        .expect("the server closes an idle connection after the handshake timeout");

    // The idle connection's slot is free again, and an open connection outlives the deadline.
    let mut client = connect_and_call(&endpoint)
        .await
        .expect("the closed connection freed its slot");
    tokio::time::sleep(limits.handshake_timeout * 3).await;
    client
        .chain_tip_change(Empty {})
        .await
        .expect("an open connection isn't closed by the handshake timeout");
}

#[tokio::test]
async fn requests_that_take_too_long_are_cancelled_but_streams_continue() {
    let limits = ServerLimits {
        request_timeout: Duration::from_secs(1),
        ..ServerLimits::default()
    };
    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES
        .zcash_deserialize_into()
        .expect("mainnet genesis test vector is a valid block");
    let read_state = GatedReadState {
        entered: Arc::new(AtomicUsize::new(0)),
        gate: Arc::new(Semaphore::new(0)),
        block,
    };
    let (_server_task, addr, _endpoint, tip_sender) =
        start_limited_server(read_state, limits).await;
    // Without a client timeout, so only the server's can end the call.
    let mut client = IndexerClient::connect(format!("http://{addr}"))
        .await
        .expect("client connects");

    // The state read never finishes, so the request times out.
    let call = client.get_block(BlockRequest {
        hash_or_height: 0u32.to_be_bytes().to_vec(),
    });
    let status = tokio::time::timeout(Duration::from_secs(3), call)
        .await
        .expect("the server ends the call")
        .expect_err("a request that takes too long fails");
    assert_eq!(status.code(), Code::Cancelled);

    // A stream that started its response keeps going after the timeout.
    let mut stream = client
        .chain_tip_change(Empty {})
        .await
        .expect("the subscription starts")
        .into_inner();
    tokio::time::sleep(limits.request_timeout * 3).await;
    tip_sender.send_best_tip_height(block::Height::MIN);
    tip_sender.send_best_tip_hash(block::Hash([0; 32]));
    tokio::time::timeout(Duration::from_secs(3), stream.next())
        .await
        .expect("the stream sends the tip change")
        .expect("the stream is still open")
        .expect("the stream sends a tip, not an error");
}
