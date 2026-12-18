//! Timing tests for the indexer gRPC server's connection limits, using its production limits.
//!
//! Most tests run on a paused clock over loopback sockets, so they check the real 10 to 90 second
//! limits without waiting for them.

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use bytes::Bytes;
use futures::StreamExt as _;
use h2::client::{ResponseFuture, SendRequest};
use hyper::http;
use prost::Message;
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream},
    net::TcpStream,
    task::JoinHandle,
    time::{sleep, timeout, Instant},
};
use tonic::{transport::Channel, Code};
use tower::BoxError;
use zebra_chain::{
    block,
    chain_tip::mock::{MockChainTip, MockChainTipSender},
};
use zebra_node_services::mempool::MempoolTxSubscriber;
use zebra_state::{ReadRequest, ReadResponse, ReadState};

use crate::indexer::{
    self,
    indexer_client::IndexerClient,
    methods::MAX_CALL_READS,
    server::{ServerLimits, MAX_CONCURRENT_STREAMS, MAX_CONNECTIONS},
    tests::run_paused,
    BlockAndHeight, BlockHashAndHeight, BlockRangeRequest, BlockRequest, Empty,
};

/// The HTTP/2 client connection preface.
const PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// An empty HTTP/2 SETTINGS frame.
const EMPTY_SETTINGS: [u8; 9] = [0, 0, 0, 4, 0, 0, 0, 0, 0];

/// An HTTP/2 SETTINGS frame with one setting, which allows 100 concurrent streams.
const ONE_SETTING: [u8; 15] = [0, 0, 6, 4, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 100];

/// An HTTP/2 WINDOW_UPDATE frame, which adds one byte to the connection's window.
const WINDOW_UPDATE: [u8; 13] = [0, 0, 4, 8, 0, 0, 0, 0, 0, 0, 0, 0, 1];

/// The length, type and flags of an HTTP/2 PING frame that isn't an answer.
const PING_HEADER: [u8; 5] = [0, 0, 8, 6, 0];

struct Server {
    _task: JoinHandle<Result<(), BoxError>>,
    addr: SocketAddr,
    tip: MockChainTipSender,
}

async fn start<S: ReadState>(read_state: S, limits: ServerLimits) -> Server {
    let (chain_tip, tip) = MockChainTip::new();
    let (mempool_tx, _) = tokio::sync::broadcast::channel(1);
    let (_task, addr) = indexer::server::init_with_limits(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        read_state,
        chain_tip,
        MempoolTxSubscriber::new(mempool_tx),
        limits,
    )
    .await
    .expect("the server binds to an ephemeral loopback port");
    // Tip changes need a hash. It is only sent here, because the mock reports a changed height and
    // a changed hash separately.
    tip.send_best_tip_hash(block::Hash([1; 32]));
    Server { _task, addr, tip }
}

/// Starts a server with its production limits, whose state must not be read.
async fn start_default() -> Server {
    start(unread_state(), ServerLimits::default()).await
}

fn one_connection() -> ServerLimits {
    ServerLimits {
        max_connections: 1,
        ..ServerLimits::default()
    }
}

fn unread_state() -> impl ReadState {
    tower::service_fn(|request: ReadRequest| async move {
        Err::<ReadResponse, BoxError>(format!("unexpected read: {request:?}").into())
    })
}

/// Opens a connection that holds a subscription. tonic reconnects a closed channel on the next
/// call, so only the subscription shows that the original connection is still open.
async fn subscribe(
    addr: SocketAddr,
) -> Result<(IndexerClient<Channel>, tonic::Streaming<BlockHashAndHeight>), BoxError> {
    let mut client = IndexerClient::connect(format!("http://{addr}")).await?;
    let stream = client.chain_tip_change(Empty {}).await?.into_inner();
    Ok((client, stream))
}

/// Sends a tip change and checks that `stream` gets it.
async fn assert_stream_works(
    server: &Server,
    stream: &mut tonic::Streaming<BlockHashAndHeight>,
    height: u32,
) {
    server.tip.send_best_tip_height(block::Height(height));
    let tip = timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("the tip change arrives")
        .expect("the stream is open")
        .expect("the stream has no error");
    assert_eq!(tip.height, height);
}

/// Reads until the server closes `socket`. Returns what it sent, and how long it took.
async fn read_until_closed(socket: &mut (impl AsyncRead + Unpin)) -> (Vec<u8>, Duration) {
    let start = Instant::now();
    let mut received = Vec::new();
    // A reset is as good as an orderly close.
    let _ = timeout(Duration::from_secs(300), socket.read_to_end(&mut received))
        .await
        .expect("the server closes the connection");
    (received, start.elapsed())
}

/// Asserts that `elapsed` is at most a second more than `expected` seconds.
fn assert_elapsed(elapsed: Duration, expected: u64) {
    let expected = Duration::from_secs(expected);
    assert!(
        elapsed >= expected && elapsed <= expected + Duration::from_secs(1),
        "expected {expected:?}, got {elapsed:?}"
    );
}

/// Opens an HTTP/2 connection with the largest flow-control windows, so only the socket buffers
/// limit what the server can send.
async fn open_h2(
    addr: SocketAddr,
) -> (SendRequest<Bytes>, h2::client::Connection<TcpStream, Bytes>) {
    h2_handshake(
        TcpStream::connect(addr).await.expect("connects"),
        MAX_WINDOW,
    )
    .await
}

/// The largest HTTP/2 flow-control window.
const MAX_WINDOW: u32 = (1 << 31) - 1;

/// The initial HTTP/2 flow-control window of a connection, which clients can't make smaller.
const DEFAULT_WINDOW: u32 = 65_535;

/// Starts an HTTP/2 connection whose streams have a flow-control window of `window`. The whole
/// connection has the same window, or the default one if that is larger.
async fn h2_handshake<IO: AsyncRead + AsyncWrite + Unpin>(
    io: IO,
    window: u32,
) -> (SendRequest<Bytes>, h2::client::Connection<IO, Bytes>) {
    h2::client::Builder::new()
        .initial_window_size(window)
        .initial_connection_window_size(window.max(DEFAULT_WINDOW))
        .handshake(io)
        .await
        .expect("the HTTP/2 handshake succeeds")
}

fn grpc_request(addr: SocketAddr, method: &str) -> http::Request<()> {
    http::Request::post(format!("http://{addr}/zebra.indexer.rpc.Indexer/{method}"))
        .header("content-type", "application/grpc")
        .header("te", "trailers") // codespell:ignore te
        .body(())
        .expect("the request is valid")
}

/// Prefixes `message` with its gRPC frame header.
fn grpc_frame(message: impl Message) -> Bytes {
    let message = message.encode_to_vec();
    let len = u32::try_from(message.len()).expect("the message is small");
    let mut frame = vec![0];
    frame.extend(len.to_be_bytes());
    frame.extend(message);
    frame.into()
}

#[test]
fn the_33rd_connection_is_closed_until_a_slot_is_free() {
    run_paused(async {
        assert_eq!(MAX_CONNECTIONS, 32);
        let server = start_default().await;

        let mut held = Vec::new();
        for _ in 0..32 {
            held.push(subscribe(server.addr).await.expect("within the limit"));
        }

        let mut extra = TcpStream::connect(server.addr).await.expect("connects");
        let (received, elapsed) = read_until_closed(&mut extra).await;
        assert!(received.is_empty(), "the server doesn't serve the 33rd");
        assert_elapsed(elapsed, 0);

        server.tip.send_best_tip_height(block::Height(1));
        for (_, stream) in &mut held {
            let tip = timeout(Duration::from_secs(5), stream.next()).await;
            tip.expect("the tip change arrives")
                .expect("the held connection is still open")
                .expect("the stream has no error");
        }

        drop(held.pop());
        timeout(Duration::from_secs(5), async {
            while subscribe(server.addr).await.is_err() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the freed slot is accepted again");
    });
}

/// The calls that fill the connection never send their messages, so they don't reach a handler or
/// use one of the server's [`MAX_CALL_READS`] slots. Only the HTTP/2 stream limit holds up the last
/// call.
#[tokio::test]
async fn one_connection_serves_exactly_64_streams_at_once() {
    assert_eq!(MAX_CONCURRENT_STREAMS, 64);
    let server = start_default().await;
    let (mut requests, connection) = open_h2(server.addr).await;
    tokio::spawn(connection);

    // The range is invalid, so the server answers the call without reading the state.
    let complete_call = |requests: &mut SendRequest<Bytes>| {
        let (response, mut body) = requests
            .send_request(grpc_request(server.addr, "GetBlockRange"), false)
            .expect("the request is sent or queued");
        let range = BlockRangeRequest {
            start_height: 1,
            end_height: 0,
        };
        body.send_data(grpc_frame(range), true)
            .expect("the message is sent or queued");
        response
    };
    let incomplete_call = |requests: &mut SendRequest<Bytes>| {
        requests
            .send_request(grpc_request(server.addr, "GetBlockRange"), false)
            .expect("the request is sent")
    };

    // The first call also makes sure that the client has the server's HTTP/2 settings.
    let mut held = Vec::new();
    for _ in 0..64 {
        timeout(Duration::from_secs(5), complete_call(&mut requests))
            .await
            .expect("there is a free stream")
            .expect("the server responds");
        held.push(incomplete_call(&mut requests));
        // The client is ready for another call once this one has its stream.
        let open = std::future::poll_fn(|cx| requests.poll_ready(cx));
        timeout(Duration::from_secs(5), open)
            .await
            .expect("there is a free stream")
            .expect("the connection is open");
    }

    // h2 clients queue streams beyond the server's limit until one closes.
    let mut extra = complete_call(&mut requests);
    timeout(Duration::from_millis(500), &mut extra)
        .await
        .expect_err("the 65th stream has to wait");

    // Dropping a call cancels it.
    drop(held.pop());
    timeout(Duration::from_secs(5), extra)
        .await
        .expect("the stream of the cancelled call is free")
        .expect("the server responds");
}

#[test]
fn a_silent_socket_is_closed_after_10_seconds() {
    run_paused(async {
        let server = start(unread_state(), one_connection()).await;
        let mut socket = TcpStream::connect(server.addr).await.expect("connects");
        let (_, elapsed) = read_until_closed(&mut socket).await;
        assert_elapsed(elapsed, 10);
        subscribe(server.addr).await.expect("its slot is free");
    });
}

#[test]
fn a_socket_that_drips_the_preface_is_closed_after_10_seconds() {
    run_paused(async {
        let server = start(unread_state(), one_connection()).await;
        let socket = TcpStream::connect(server.addr).await.expect("connects");
        let (mut read, mut write) = socket.into_split();

        let sent = Arc::new(AtomicUsize::new(0));
        let counter = sent.clone();
        let drip = tokio::spawn(async move {
            for byte in PREFACE {
                if write.write_all(&[*byte]).await.is_err() {
                    break;
                }
                counter.fetch_add(1, Ordering::SeqCst);
                sleep(Duration::from_secs(3)).await;
            }
        });
        let (_, elapsed) = read_until_closed(&mut read).await;
        assert_elapsed(elapsed, 10);
        assert_eq!(
            sent.load(Ordering::SeqCst),
            4,
            "bytes sent at 0, 3, 6 and 9 s"
        );
        drip.abort();
        subscribe(server.addr).await.expect("its slot is free");
    });
}

#[test]
fn a_socket_that_stalls_before_its_settings_is_closed_after_10_seconds() {
    run_paused(async {
        for after_preface in [
            [].as_slice(),
            // Part of a frame header, part of the settings, and another frame.
            &EMPTY_SETTINGS[..8],
            &ONE_SETTING[..14],
            &WINDOW_UPDATE,
        ] {
            let server = start(unread_state(), one_connection()).await;
            let mut socket = TcpStream::connect(server.addr).await.expect("connects");
            socket
                .write_all(&[PREFACE.as_slice(), after_preface].concat())
                .await
                .expect("the socket is open");
            let (_, elapsed) = read_until_closed(&mut socket).await;
            assert_elapsed(elapsed, 10);
            subscribe(server.addr).await.expect("its slot is free");
        }
    });
}

/// Uses real time, because the server can miss data that arrives in pieces on a paused clock.
#[tokio::test]
async fn a_handshake_that_arrives_in_pieces_is_accepted() {
    let limits = ServerLimits {
        handshake_timeout: Duration::from_secs(1),
        ..one_connection()
    };
    for piece_len in [1, 7, 30] {
        let server = start(unread_state(), limits).await;
        let mut socket = TcpStream::connect(server.addr).await.expect("connects");
        for piece in [PREFACE.as_slice(), &ONE_SETTING]
            .concat()
            .chunks(piece_len)
        {
            socket.write_all(piece).await.expect("the socket is open");
            sleep(Duration::from_millis(5)).await;
        }
        let mut received = Vec::new();
        timeout(
            limits.handshake_timeout * 2,
            socket.read_to_end(&mut received),
        )
        .await
        .expect_err("the connection outlives the handshake timeout");
    }
}

#[test]
fn a_quiet_subscriber_stays_connected() {
    run_paused(async {
        let server = start_default().await;
        let (_client, mut stream) = subscribe(server.addr).await.expect("connects");
        for height in 1..=3 {
            sleep(Duration::from_secs(90)).await;
            assert_stream_works(&server, &mut stream, height).await;
        }
    });
}

#[test]
fn a_subscriber_that_is_quiet_after_a_message_stays_connected() {
    run_paused(async {
        let server = start_default().await;
        let (_client, mut stream) = subscribe(server.addr).await.expect("connects");
        assert_stream_works(&server, &mut stream, 1).await;
        sleep(Duration::from_secs(600)).await;
        assert_stream_works(&server, &mut stream, 2).await;
    });
}

#[test]
fn a_quiet_connection_without_calls_stays_connected() {
    run_paused(async {
        let server = start_default().await;
        let (_requests, connection) = open_h2(server.addr).await;
        // Polling the connection answers pings.
        timeout(Duration::from_secs(300), connection)
            .await
            .expect_err("the connection stays open");
    });
}

#[test]
fn a_slow_block_range_outlives_the_request_timeout() {
    run_paused(async {
        // Every block takes longer to read than the request timeout.
        let read_state = tower::service_fn(|request: ReadRequest| async move {
            Ok::<_, BoxError>(match request {
                ReadRequest::FinalizedTip => {
                    ReadResponse::Tip(Some((block::Height(2), block::Hash([0; 32]))))
                }
                ReadRequest::RawBlocksByHeightRange { start, .. } => {
                    sleep(Duration::from_secs(35)).await;
                    ReadResponse::RawBlocks(vec![(start, vec![0; 8].into())])
                }
                request => panic!("unexpected read: {request:?}"),
            })
        });
        let server = start(read_state, ServerLimits::default()).await;
        let mut client = IndexerClient::connect(format!("http://{}", server.addr))
            .await
            .expect("connects");

        let start = Instant::now();
        let blocks: Vec<_> = client
            .get_block_range(BlockRangeRequest {
                start_height: 0,
                end_height: 2,
            })
            .await
            .expect("the stream starts")
            .into_inner()
            .map(|block| block.expect("the stream has no error").height)
            .collect()
            .await;
        assert_eq!(blocks, [0, 1, 2]);
        assert_elapsed(start.elapsed(), 105);
    });
}

#[test]
fn a_stalled_unary_call_is_cancelled_after_30_seconds() {
    run_paused(async {
        let read_state = tower::service_fn(|_: ReadRequest| {
            std::future::pending::<Result<ReadResponse, BoxError>>()
        });
        let server = start(read_state, ServerLimits::default()).await;
        let mut client = IndexerClient::connect(format!("http://{}", server.addr))
            .await
            .expect("connects");
        let start = Instant::now();
        let call = client.get_block(BlockRequest {
            hash_or_height: vec![0; 4],
        });
        let status = timeout(Duration::from_secs(300), call)
            .await
            .expect("the server ends the call")
            .expect_err("the read never finishes");
        assert_eq!(status.code(), Code::Cancelled);
        assert_elapsed(start.elapsed(), 30);
    });
}

/// Retries calls that time out because state reads are stalled. The reads they leave behind run in
/// `spawn_blocking` tasks, which can't be cancelled, so they have to keep their slots.
#[tokio::test]
async fn timed_out_calls_do_not_pile_up_stalled_reads() {
    let started = Arc::new(AtomicUsize::new(0));
    let (release, stalled) = std::sync::mpsc::channel::<()>();
    let stalled = Arc::new(std::sync::Mutex::new(stalled));
    let read_state = {
        let started = started.clone();
        tower::service_fn(move |request: ReadRequest| {
            let (started, stalled) = (started.clone(), stalled.clone());
            async move {
                tokio::task::spawn_blocking(move || {
                    started.fetch_add(1, Ordering::SeqCst);
                    // Returns once `release` is dropped.
                    let _ = stalled.lock().map(|stalled| stalled.recv());
                })
                .await?;
                Ok::<_, BoxError>(match request {
                    ReadRequest::RawBlock(_) => ReadResponse::RawBlock(None),
                    ReadRequest::FinalizedTip => ReadResponse::Tip(None),
                    request => panic!("unexpected read: {request:?}"),
                })
            }
        })
    };
    let limits = ServerLimits {
        request_timeout: Duration::from_millis(500),
        ..ServerLimits::default()
    };
    let server = start(read_state, limits).await;
    let client = IndexerClient::connect(format!("http://{}", server.addr))
        .await
        .expect("connects");
    let get_block = || {
        let mut client = client.clone();
        async move {
            let hash_or_height = vec![0; 4];
            client.get_block(BlockRequest { hash_or_height }).await
        }
    };
    let get_block_range = || {
        let mut client = client.clone();
        async move {
            let range = BlockRangeRequest {
                start_height: 0,
                end_height: 0,
            };
            client.get_block_range(range).await
        }
    };

    // Range calls have their own limit of 8 for each connection, and time out just the same.
    for _ in 0..3 {
        let blocks = futures::future::join_all((0..40).map(|_| get_block()));
        let ranges = futures::future::join_all((0..8).map(|_| get_block_range()));
        let (blocks, ranges) = tokio::join!(blocks, ranges);
        for result in blocks {
            let status = result.expect_err("the reads are stalled");
            assert_eq!(status.code(), Code::Cancelled);
        }
        for result in ranges {
            let status = result.expect_err("the reads are stalled");
            assert_eq!(status.code(), Code::Cancelled);
        }
    }
    assert_eq!(
        started.load(Ordering::SeqCst),
        MAX_CALL_READS,
        "144 calls only start as many reads as there are slots"
    );

    // The slots are free again once the reads end, not when their calls did.
    drop(release);
    let status = get_block().await.expect_err("there is no block");
    assert_eq!(status.code(), Code::NotFound);
}

#[test]
fn a_request_whose_message_never_arrives_is_cancelled_after_30_seconds() {
    run_paused(async {
        let server = start_default().await;
        let (mut requests, connection) = open_h2(server.addr).await;
        tokio::spawn(connection);

        let start = Instant::now();
        let (response, _body) = requests
            .send_request(grpc_request(server.addr, "GetBlock"), false)
            .expect("the request is sent");
        let response = timeout(Duration::from_secs(300), response)
            .await
            .expect("the server ends the call")
            .expect("the server responds");
        assert_eq!(response.headers()["grpc-status"], "1");
        assert_elapsed(start.elapsed(), 30);
    });
}

#[test]
fn a_peer_that_ignores_pings_is_closed_after_90_seconds() {
    run_paused(async {
        // The preface and a SETTINGS frame are enough to pass the handshake timeout.
        for settings in [EMPTY_SETTINGS.as_slice(), &ONE_SETTING] {
            let server = start(unread_state(), one_connection()).await;
            let mut socket = TcpStream::connect(server.addr).await.expect("connects");
            socket
                .write_all(&[PREFACE.as_slice(), settings].concat())
                .await
                .expect("the socket is open");
            let (received, elapsed) = read_until_closed(&mut socket).await;
            assert!(
                received.windows(5).any(|bytes| bytes == PING_HEADER),
                "the server sends a ping first"
            );
            assert_elapsed(elapsed, 90);
            subscribe(server.addr).await.expect("its slot is free");
        }
    });
}

/// Connects over a link that passes on what the server sends at 100 KB/s, and what the client sends
/// straight away.
async fn connect_slowly(addr: SocketAddr) -> DuplexStream {
    let socket = TcpStream::connect(addr).await.expect("connects");
    let (mut from_server, mut to_server) = socket.into_split();
    let (client, link) = tokio::io::duplex(64 * 1024);
    let (mut from_client, mut to_client) = tokio::io::split(link);
    tokio::spawn(async move { tokio::io::copy(&mut from_client, &mut to_server).await });
    tokio::spawn(async move {
        let mut data = vec![0; 50_000];
        while let Ok(len @ 1..) = from_server.read(&mut data).await {
            if to_client.write_all(&data[..len]).await.is_err() {
                break;
            }
            sleep(Duration::from_millis(500)).await;
        }
        let _ = to_client.shutdown().await;
    });
    client
}

/// Downloads a block range at 100 KB/s. The server's pings wait behind the data in the socket
/// buffers, so this client can need about 40 seconds to answer one.
async fn slow_block_range_stays_connected(duration: Duration) {
    const BLOCKS_PER_READ: u32 = 4;
    let read_state = tower::service_fn(|request: ReadRequest| async move {
        Ok::<_, BoxError>(match request {
            ReadRequest::FinalizedTip => {
                ReadResponse::Tip(Some((block::Height(1_000_000), block::Hash([0; 32]))))
            }
            ReadRequest::RawBlocksByHeightRange { start, .. } => ReadResponse::RawBlocks(
                (start.0..start.0 + BLOCKS_PER_READ)
                    .map(|height| (block::Height(height), vec![0; 2_000_000].into()))
                    .collect(),
            ),
            request => panic!("unexpected read: {request:?}"),
        })
    });
    let server = start(read_state, ServerLimits::default()).await;

    let client = connect_slowly(server.addr).await;
    let (mut requests, connection) = h2_handshake(client, MAX_WINDOW).await;
    let connection = tokio::spawn(connection);
    let (response, mut request) = requests
        .send_request(grpc_request(server.addr, "GetBlockRange"), false)
        .expect("the request is sent");
    request
        .send_data(
            grpc_frame(BlockRangeRequest {
                start_height: 0,
                end_height: 1_000_000,
            }),
            true,
        )
        .expect("the message is sent");
    let mut body = response.await.expect("the server responds").into_body();

    let mut received = 0;
    let _ = timeout(duration, async {
        while let Some(data) = body.data().await {
            let len = data.expect("the server keeps the connection open").len();
            received += len;
            body.flow_control()
                .release_capacity(len)
                .expect("the data was received");
        }
        panic!("the range ended early");
    })
    .await;
    assert!(!connection.is_finished(), "the connection is still open");
    assert!(received > 10_000_000, "only received {received} bytes");
}

#[test]
fn a_slow_reader_that_keeps_reading_stays_connected() {
    run_paused(async {
        slow_block_range_stays_connected(Duration::from_secs(600)).await;
    });
}

/// Confirms the paused-clock result against real kernel timers.
#[tokio::test]
#[ignore = "waits 5 minutes"]
async fn a_slow_reader_that_keeps_reading_stays_connected_in_real_time() {
    slow_block_range_stays_connected(Duration::from_secs(300)).await;
}

/// A state where every block is 2 MB.
fn large_blocks() -> impl ReadState {
    const BLOCK_SIZE: usize = 2_000_000;
    tower::service_fn(|request: ReadRequest| async move {
        Ok::<_, BoxError>(match request {
            ReadRequest::RawBlock(_) => {
                let mut block = zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES.to_vec();
                block.resize(BLOCK_SIZE, 0);
                ReadResponse::RawBlock(Some(block.into()))
            }
            request => panic!("unexpected read: {request:?}"),
        })
    })
}

/// Requests `calls` blocks at once.
fn request_blocks(
    addr: SocketAddr,
    requests: &mut SendRequest<Bytes>,
    calls: usize,
) -> Vec<ResponseFuture> {
    (0..calls)
        .map(|_| {
            let (response, mut body) = requests
                .send_request(grpc_request(addr, "GetBlock"), false)
                .expect("the request is sent");
            body.send_data(
                grpc_frame(BlockRequest {
                    hash_or_height: vec![0; 4],
                }),
                true,
            )
            .expect("the message is sent");
            response
        })
        .collect()
}

/// Opens a connection, requests `calls` 2 MB blocks, and stops reading after the first response.
/// Returns whether its slot is free `wait` later.
async fn slot_is_free_after_a_client_stops_reading(calls: usize, wait: Duration) -> bool {
    let server = start(large_blocks(), one_connection()).await;

    let (mut requests, mut connection) = open_h2(server.addr).await;
    let mut responses = request_blocks(server.addr, &mut requests, calls);
    // Send the requests and read until the first response, then never poll the connection again.
    let first = responses.remove(0);
    tokio::select! {
        response = first => assert_eq!(response.expect("a response").status(), 200),
        result = &mut connection => panic!("the connection ended: {result:?}"),
    }

    sleep(wait).await;
    let free = subscribe(server.addr).await.is_ok();
    // Closing the socket always frees the slot, so a held slot is this connection's.
    drop((connection, requests, responses));
    sleep(Duration::from_secs(1)).await;
    subscribe(server.addr).await.expect("the slot is free");
    free
}

/// The server can still write to this client, so it can send its ping and close the connection.
#[test]
fn a_client_that_stops_reading_with_room_in_its_buffers_is_closed() {
    run_paused(async {
        assert!(slot_is_free_after_a_client_stops_reading(1, Duration::from_secs(120)).await);
    });
}

#[test]
fn a_client_that_stops_reading_with_full_buffers_is_closed() {
    run_paused(async {
        assert!(
            slot_is_free_after_a_client_stops_reading(60, Duration::from_secs(600)).await,
            "the write timeout frees the slot of a client that stopped reading"
        );
    });
}

/// Confirms the paused-clock result against real kernel timers.
#[tokio::test]
#[ignore = "waits 2 minutes"]
async fn a_client_that_stops_reading_with_full_buffers_is_closed_in_real_time() {
    assert!(
        slot_is_free_after_a_client_stops_reading(60, Duration::from_secs(120)).await,
        "the write timeout frees the slot of a client that stopped reading"
    );
}

/// Requests 64 blocks of 2 MB with a flow-control window of `window`, never makes room in it, and
/// answers pings. Returns how long the server keeps the connection.
async fn time_until_a_full_window_is_closed(window: u32) -> Duration {
    let server = start(large_blocks(), one_connection()).await;
    let socket = TcpStream::connect(server.addr).await.expect("connects");
    let (mut requests, connection) = h2_handshake(socket, window).await;
    let start = Instant::now();
    // Dropping the responses would cancel the calls.
    let _responses = request_blocks(server.addr, &mut requests, 64);
    // Polling the connection answers pings.
    let _ = timeout(Duration::from_secs(600), connection)
        .await
        .expect("the server closes the connection");
    let elapsed = start.elapsed();
    subscribe(server.addr).await.expect("its slot is free");
    elapsed
}

#[test]
fn a_client_that_answers_pings_with_a_full_window_is_closed_after_90_seconds() {
    run_paused(async {
        for window in [0, DEFAULT_WINDOW] {
            assert_elapsed(time_until_a_full_window_is_closed(window).await, 90);
        }
    });
}

/// Confirms the paused-clock result against real kernel timers.
#[tokio::test]
#[ignore = "waits 90 seconds"]
async fn a_client_that_answers_pings_with_a_full_window_is_closed_in_real_time() {
    assert_elapsed(time_until_a_full_window_is_closed(0).await, 90);
}

/// A client with a full window can't keep its unread responses by making and cancelling more calls.
#[test]
fn cancelling_calls_does_not_keep_a_stalled_connection_open() {
    run_paused(async {
        let server = start(large_blocks(), one_connection()).await;
        let socket = TcpStream::connect(server.addr).await.expect("connects");
        let (mut requests, connection) = h2_handshake(socket, 0).await;
        let start = Instant::now();
        let _stalled = request_blocks(server.addr, &mut requests, 32);
        let addr = server.addr;
        let cancel = async move {
            loop {
                sleep(Duration::from_secs(10)).await;
                let call = request_blocks(addr, &mut requests, 1).remove(0);
                // The response has started, so dropping it cancels a call with unsent data.
                match call.await {
                    Ok(response) => assert_eq!(response.status(), 200),
                    Err(_) => std::future::pending().await,
                }
            }
        };
        timeout(Duration::from_secs(600), async {
            tokio::select! {
                _ = connection => {}
                () = cancel => unreachable!("the client never stops cancelling calls"),
            }
        })
        .await
        .expect("the server closes the connection");
        assert_elapsed(start.elapsed(), 90);
        subscribe(server.addr).await.expect("its slot is free");
    });
}

/// Lets the client and the server handle everything they have sent each other, without letting the
/// paused clock skip ahead. The clock only skips when every task is waiting.
async fn settle() {
    for _ in 0..10_000 {
        tokio::task::yield_now().await;
    }
}

/// Requests blocks with a zero window, and cancels all of them after `held`. Then waits for `idle`
/// and does it again. Returns how long the server keeps the connection.
async fn time_until_replaced_calls_are_closed(held: Duration, idle: Duration) -> Duration {
    let server = start(large_blocks(), one_connection()).await;
    let socket = TcpStream::connect(server.addr).await.expect("connects");
    // Otherwise the kernel can hold back small writes for longer than `settle` takes.
    socket.set_nodelay(true).expect("the socket is open");
    let (mut requests, connection) = h2_handshake(socket, 0).await;
    let start = Instant::now();
    let addr = server.addr;
    let replace = async move {
        loop {
            let calls = request_blocks(addr, &mut requests, 32);
            settle().await;
            // Once the responses have started, dropping them cancels calls with unsent data.
            let Ok(responses) = futures::future::try_join_all(calls).await else {
                return std::future::pending().await;
            };
            sleep(held).await;
            drop(responses);
            settle().await;
            sleep(idle).await;
        }
    };
    timeout(Duration::from_secs(1200), async {
        tokio::select! {
            _ = connection => {}
            () = replace => unreachable!("the client never stops replacing calls"),
        }
    })
    .await
    .expect("the server closes the connection");
    let elapsed = start.elapsed();
    subscribe(server.addr).await.expect("its slot is free");
    elapsed
}

/// A client with a full window can't restart the wait by cancelling all its calls at once, even just
/// before the wait ends.
#[test]
fn replacing_every_call_does_not_keep_a_stalled_connection_open() {
    run_paused(async {
        for held in [10, 40, 89] {
            let held = Duration::from_secs(held);
            let elapsed = time_until_replaced_calls_are_closed(held, Duration::ZERO).await;
            assert_elapsed(elapsed, 90);
        }
    });
}

/// The wait is paused while the client has no calls. The server has data to send for 40 seconds of
/// every 100, so it reaches 90 seconds in the third round.
#[test]
fn time_without_calls_does_not_count_as_a_stall() {
    run_paused(async {
        let (held, idle) = (Duration::from_secs(40), Duration::from_secs(60));
        assert_elapsed(time_until_replaced_calls_are_closed(held, idle).await, 210);
    });
}

/// Calls a streaming `method` with a flow-control window of `window`, on a connection that answers
/// pings in the background. Returns the body of the response, and the connection's task.
async fn open_stream(
    addr: SocketAddr,
    window: usize,
    method: &str,
    message: impl Message,
) -> (h2::RecvStream, JoinHandle<()>) {
    let window = u32::try_from(window).expect("the window is small");
    let socket = TcpStream::connect(addr).await.expect("connects");
    let (mut requests, connection) = h2_handshake(socket, window).await;
    let connection = tokio::spawn(async move {
        let _ = connection.await;
    });
    let (response, mut request) = requests
        .send_request(grpc_request(addr, method), false)
        .expect("the request is sent");
    request
        .send_data(grpc_frame(message), true)
        .expect("the message is sent");
    let response = response.await.expect("the server responds");
    assert_eq!(response.status(), 200);
    (response.into_body(), connection)
}

/// Receives exactly `len` bytes, without making room for more.
async fn receive(body: &mut h2::RecvStream, len: usize) {
    let mut received = 0;
    while received < len {
        let data = body.data().await.expect("the stream hasn't ended");
        received += data.expect("the connection is open").len();
    }
    assert_eq!(received, len);
}

/// Asserts that the server closes the connection `expected` seconds from now.
async fn assert_closes_after(connection: JoinHandle<()>, expected: u64) {
    let start = Instant::now();
    timeout(Duration::from_secs(600), connection)
        .await
        .expect("the server closes the connection")
        .expect("the task doesn't panic");
    assert_elapsed(start.elapsed(), expected);
}

/// A state with a long finalized chain, where a block range read returns one 8-byte block.
fn small_blocks() -> impl ReadState {
    tower::service_fn(|request: ReadRequest| async move {
        Ok::<_, BoxError>(match request {
            ReadRequest::FinalizedTip => {
                ReadResponse::Tip(Some((block::Height(100), block::Hash([0; 32]))))
            }
            ReadRequest::RawBlocksByHeightRange { start, .. } => {
                ReadResponse::RawBlocks(vec![(start, vec![0; 8].into())])
            }
            request => panic!("unexpected read: {request:?}"),
        })
    })
}

/// A block range of [`small_blocks`], and the length of each of its messages.
fn small_block_range() -> (BlockRangeRequest, usize) {
    let range = BlockRangeRequest {
        start_height: 1,
        end_height: 100,
    };
    let message = BlockAndHeight {
        height: 1,
        data: vec![0; 8],
    };
    (range, grpc_frame(message).len())
}

/// The server never polls a stream whose window starts at zero, so it can't rely on that to see
/// whether the stream has messages.
#[test]
fn a_subscriber_with_a_zero_window_is_only_closed_once_it_has_messages() {
    run_paused(async {
        let server = start(unread_state(), one_connection()).await;
        let (_body, connection) = open_stream(server.addr, 0, "ChainTipChange", Empty {}).await;
        sleep(Duration::from_secs(600)).await;
        assert!(!connection.is_finished(), "there is nothing to send");

        server.tip.send_best_tip_height(block::Height(1));
        assert_closes_after(connection, 90).await;
        subscribe(server.addr).await.expect("its slot is free");
    });
}

/// The first message uses up the window exactly, so the server has nothing left over from it.
#[test]
fn a_subscriber_with_a_used_up_window_is_only_closed_once_it_has_messages() {
    run_paused(async {
        let server = start(unread_state(), one_connection()).await;
        let message = BlockHashAndHeight::new(block::Hash([1; 32]), block::Height(1));
        let len = grpc_frame(message).len();
        let (mut body, connection) =
            open_stream(server.addr, len, "ChainTipChange", Empty {}).await;
        server.tip.send_best_tip_height(block::Height(1));
        receive(&mut body, len).await;
        sleep(Duration::from_secs(600)).await;
        assert!(!connection.is_finished(), "there is nothing to send");

        server.tip.send_best_tip_height(block::Height(2));
        assert_closes_after(connection, 90).await;
        subscribe(server.addr).await.expect("its slot is free");
    });
}

/// An idle reflection stream has nothing to send, but it doesn't hide the unsent data of the
/// connection's other streams.
#[test]
fn an_idle_reflection_stream_with_a_zero_window_stays_connected() {
    run_paused(async {
        let server = start(unread_state(), one_connection()).await;
        let socket = TcpStream::connect(server.addr).await.expect("connects");
        let (mut requests, connection) = h2_handshake(socket, 0).await;
        let connection = tokio::spawn(async move {
            let _ = connection.await;
        });

        let mut request = grpc_request(server.addr, "");
        *request.uri_mut() = format!(
            "http://{}/grpc.reflection.v1.ServerReflection/ServerReflectionInfo",
            server.addr
        )
        .parse()
        .expect("the URI is valid");
        // The client never sends a message, and keeps its side of the stream open.
        let (reflection, _reflection_request) = requests
            .send_request(request, false)
            .expect("the request is sent");
        let reflection = reflection.await.expect("the server responds");
        assert_eq!(reflection.status(), 200);
        assert!(
            !reflection.headers().contains_key("grpc-status"),
            "the stream is open"
        );
        sleep(Duration::from_secs(600)).await;
        assert!(!connection.is_finished(), "there is nothing to send");

        let (subscription, mut request) = requests
            .send_request(grpc_request(server.addr, "ChainTipChange"), false)
            .expect("the request is sent");
        request
            .send_data(grpc_frame(Empty {}), true)
            .expect("the message is sent");
        let _subscription = subscription.await.expect("the server responds");
        server.tip.send_best_tip_height(block::Height(1));
        assert_closes_after(connection, 90).await;
        subscribe(server.addr).await.expect("its slot is free");
    });
}

/// The server's reflection service still answers requests.
#[tokio::test]
async fn reflection_lists_the_indexer_service() {
    use tonic_reflection::pb::v1::{
        server_reflection_client::ServerReflectionClient,
        server_reflection_request::MessageRequest, server_reflection_response::MessageResponse,
        ServerReflectionRequest,
    };

    let server = start_default().await;
    let channel = Channel::from_shared(format!("http://{}", server.addr))
        .expect("the URI is valid")
        .connect()
        .await
        .expect("connects");
    let mut client = ServerReflectionClient::new(channel);
    let request = ServerReflectionRequest {
        host: String::new(),
        message_request: Some(MessageRequest::ListServices(String::new())),
    };
    let mut responses = client
        .server_reflection_info(tokio_stream::iter([request]))
        .await
        .expect("the server responds")
        .into_inner();
    let response = timeout(Duration::from_secs(5), responses.next())
        .await
        .expect("the response arrives")
        .expect("the stream is open")
        .expect("the stream has no error");
    let Some(MessageResponse::ListServicesResponse(list)) = response.message_response else {
        panic!("unexpected response: {response:?}");
    };
    assert!(list
        .service
        .iter()
        .any(|service| service.name == "zebra.indexer.rpc.Indexer"));
}

#[test]
fn a_block_range_that_stalls_between_blocks_is_closed_after_90_seconds() {
    run_paused(async {
        let server = start(small_blocks(), one_connection()).await;
        let (range, len) = small_block_range();
        let (mut body, connection) = open_stream(server.addr, len, "GetBlockRange", range).await;
        receive(&mut body, len).await;
        assert_closes_after(connection, 90).await;
        subscribe(server.addr).await.expect("its slot is free");
    });
}

/// Takes one block every 30 seconds, with a window that each block uses up exactly.
#[test]
fn a_slow_reader_that_stalls_between_blocks_stays_connected() {
    run_paused(async {
        let server = start(small_blocks(), one_connection()).await;
        let (range, len) = small_block_range();
        let (mut body, connection) = open_stream(server.addr, len, "GetBlockRange", range).await;
        for _ in 0..20 {
            receive(&mut body, len).await;
            sleep(Duration::from_secs(30)).await;
            body.flow_control()
                .release_capacity(len)
                .expect("the data was received");
        }
        assert!(!connection.is_finished(), "the connection is still open");
    });
}

/// Takes 500 bytes of a block every 20 seconds, so a 16 KiB HTTP/2 frame would take 11 minutes.
#[test]
fn a_client_that_takes_a_few_bytes_at_a_time_stays_connected() {
    run_paused(async {
        const WINDOW: u32 = 500;
        const READS: usize = 30;

        let server = start(large_blocks(), one_connection()).await;
        let socket = TcpStream::connect(server.addr).await.expect("connects");
        let (mut requests, connection) = h2_handshake(socket, WINDOW).await;
        let connection = tokio::spawn(connection);
        let response = request_blocks(server.addr, &mut requests, 1).remove(0);
        let mut body = response.await.expect("the server responds").into_body();

        for _ in 0..READS {
            let mut received = 0;
            // Use up the whole window.
            while received < 500 {
                let data = body.data().await.expect("the block isn't complete");
                received += data.expect("the server keeps the connection open").len();
            }
            sleep(Duration::from_secs(20)).await;
            body.flow_control()
                .release_capacity(received)
                .expect("the data was received");
        }
        assert!(!connection.is_finished(), "the connection is still open");
    });
}

/// Downloads 64 blocks of 2 MB at 100 KB/s at the same time, so no block finishes for minutes.
async fn slow_blocks_stay_connected(window: u32, duration: Duration) {
    let server = start(large_blocks(), ServerLimits::default()).await;
    let client = connect_slowly(server.addr).await;
    let (mut requests, connection) = h2_handshake(client, window).await;
    let connection = tokio::spawn(connection);

    let received = AtomicUsize::new(0);
    let reads = request_blocks(server.addr, &mut requests, 64)
        .into_iter()
        .map(|response| async {
            let mut body = response.await.expect("the server responds").into_body();
            while let Some(data) = body.data().await {
                let len = data.expect("the server keeps the connection open").len();
                received.fetch_add(len, Ordering::SeqCst);
                body.flow_control()
                    .release_capacity(len)
                    .expect("the data was received");
            }
        });
    let _ = timeout(duration, futures::future::join_all(reads)).await;
    assert!(!connection.is_finished(), "the connection is still open");
    let received = received.into_inner();
    assert!(received > 10_000_000, "only received {received} bytes");
}

#[test]
fn a_slow_reader_of_many_blocks_stays_connected() {
    run_paused(async {
        slow_blocks_stay_connected(MAX_WINDOW, Duration::from_secs(600)).await;
    });
}

/// Uses a small window, which can only be tested in real time: the paused clock skips ahead while
/// the client's window updates are on their way to the server.
#[tokio::test]
#[ignore = "waits 5 minutes"]
async fn a_slow_reader_of_many_blocks_stays_connected_in_real_time() {
    slow_blocks_stay_connected(DEFAULT_WINDOW, Duration::from_secs(300)).await;
}

/// Counts the warnings about the connection limit.
struct LimitWarnings(Arc<AtomicUsize>);

impl tracing::Subscriber for LimitWarnings {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if event.metadata().fields().field("max_connections").is_some() {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

#[test]
fn rejected_connections_are_logged_at_most_once_a_minute() {
    run_paused(async {
        let warnings = Arc::new(AtomicUsize::new(0));
        let _guard = tracing::subscriber::set_default(LimitWarnings(warnings.clone()));
        let server = start(unread_state(), one_connection()).await;
        let _held = subscribe(server.addr).await.expect("within the limit");

        let reject = || async {
            let mut extra = TcpStream::connect(server.addr).await.expect("connects");
            read_until_closed(&mut extra).await;
        };
        for _ in 0..5 {
            reject().await;
        }
        assert_eq!(warnings.load(Ordering::SeqCst), 1);

        sleep(Duration::from_secs(61)).await;
        reject().await;
        reject().await;
        assert_eq!(warnings.load(Ordering::SeqCst), 2);
    });
}
