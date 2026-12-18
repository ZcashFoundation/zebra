//! A tonic RPC server for Zebra's indexer API.

use std::{
    convert::Infallible,
    future::Future,
    io,
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use hyper::http;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinHandle,
    time::{Instant, Sleep},
};
use tokio_stream::StreamExt;
use tonic::{
    service::{LayerExt as _, Routes},
    transport::{
        server::{Connected, TcpIncoming},
        Server,
    },
};
use tower::{util::MapResponseLayer, BoxError, ServiceExt as _};
use zebra_chain::chain_tip::ChainTip;
use zebra_node_services::mempool::MempoolTxSubscriber;
use zebra_state::ReadState;

use crate::{
    indexer::{
        indexer_server::IndexerServer,
        methods::{
            MAX_BLOCK_RANGE_STREAMS, MAX_BLOCK_RANGE_STREAMS_PER_CONNECTION, MAX_CALL_READS,
        },
        unsent::{TrackedBody, TracksQueue, UnsentResponses, WrittenFrames},
    },
    server::OPENED_RPC_ENDPOINT_MSG,
};

/// Maximum concurrent HTTP/2 streams per connection.
///
/// Lets single-connection indexers pipeline concurrent `GetBlock` requests
/// alongside long-lived change streams.
///
/// Paired with [`MAX_DECODING_MESSAGE_SIZE`], this bounds the encoded request
/// messages one connection can have buffered for decoding at
/// `64 * 16 KiB = 1 MiB`, down from `20 * 4 MiB = 80 MiB` under tonic's
/// default 4 MiB decode cap. The bound covers incoming request payloads only. It
/// excludes decoded request objects, state reads, and outgoing response buffers,
/// such as unary `GetBlock` responses held while the client's HTTP/2 receive
/// window is zero. It is also per connection: see [`MAX_CONNECTIONS`].
pub(super) const MAX_CONCURRENT_STREAMS: u32 = 64;

/// Maximum number of connections the indexer gRPC server accepts at once.
///
/// The per-connection limits only bound the whole server together with this one. Unread
/// `GetBlock` responses can hold about 128 MB on one connection, so about 4 GB on all of them.
/// The server closes connections over the limit as soon as it accepts them.
/// [`RESPONSE_STALL_TIMEOUT`] closes a connection that takes no response data at all, but a client
/// that keeps reading one stream can hold its other unread responses for as long as it likes.
pub(super) const MAX_CONNECTIONS: usize = 32;

/// How often the server logs that it is closing connections over the limit.
const CONNECTION_LIMIT_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// How long a new connection has to send its side of the HTTP/2 handshake: the connection preface
/// and a SETTINGS frame. After that, keepalive only closes peers that stop answering pings, so an
/// idle HTTP/2 client keeps its slot.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the server waits for a request's body to arrive and its handler to start a response,
/// before it fails the call with `CANCELLED`.
///
/// The wait starts once the server has received the request headers, so it doesn't limit how long a
/// client takes to send them. A streaming response can run for as long as its own rules allow.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The length of the HTTP/2 client connection preface, `PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n`.
const HTTP2_PREFACE_LEN: usize = 24;

/// The length of the header of every HTTP/2 frame.
const HTTP2_FRAME_HEADER_LEN: usize = 9;

/// The type of an HTTP/2 SETTINGS frame.
const HTTP2_SETTINGS_TYPE: u8 = 4;

/// The flag of an HTTP/2 SETTINGS frame that only acknowledges the peer's settings.
const HTTP2_SETTINGS_ACK: u8 = 1;

/// Maximum active streaming subscriptions (`ChainTipChange`, `NonFinalizedStateChange`,
/// and `MempoolChange`) on each indexer gRPC connection.
///
/// Kept separate from [`MAX_CONCURRENT_STREAMS`] so raising HTTP/2 stream concurrency
/// for unary `GetBlock` pipelining does not multiply long-lived subscription tasks and
/// their replay/response buffers.
///
/// A subscription keeps its slot until both its listener task and its response
/// stream are dropped. A client that stops reading loses its listener task after
/// the send timeout, but the response stream, and therefore the slot, is only
/// released when the client reads to the end of the stream, cancels the call, or
/// the connection closes, for example when HTTP/2 keepalive detects a dead peer.
pub(super) const MAX_ACTIVE_SUBSCRIPTIONS: usize = 20;

/// Maximum encoded size of an incoming indexer or reflection gRPC request, in bytes.
///
/// The largest valid indexer request is `NonFinalizedStateChangeRequest` with
/// [`zebra_state::MAX_NON_FINALIZED_CHAIN_FORKS_TEST_NETWORKS`] (100) 32-byte
/// hashes, which encodes to 3,400 bytes (`100 * (1 tag + 1 length + 32 payload)`).
/// A 16 KiB cap leaves headroom for protobuf framing and reflection queries while
/// bounding pre-handler decode buffers and repeated-field expansion.
pub(super) const MAX_DECODING_MESSAGE_SIZE: usize = 16 * 1024;

/// Interval between HTTP/2 keepalive pings sent to detect dead connections.
const HTTP2_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// Timeout for HTTP/2 keepalive pings before the connection is closed.
///
/// A ping waits behind the response data already in the socket buffers, about 4 MB for a slow
/// client with large HTTP/2 windows, such as tonic's defaults. This leaves a client that reads
/// 75 KB/s or more enough time to reach the ping and answer it.
const HTTP2_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long the server waits for the client's socket to accept more data before it closes the
/// connection.
///
/// Keepalive can't close a connection whose socket buffers are full: the HTTP/2 connection waits to
/// write its final frames first. This gives that client as long as keepalive gives a silent one.
/// Any write restarts the wait, so a client that keeps reading slowly isn't closed. The kernel only
/// accepts more data once about a third of its send buffer is free, so on Linux, with the default
/// 4 MiB maximum buffer, "slowly" means at least about 16 KB/s.
const WRITE_STALL_TIMEOUT: Duration =
    HTTP2_KEEPALIVE_INTERVAL.saturating_add(HTTP2_KEEPALIVE_TIMEOUT);

/// How long the server waits for a client to take more of its responses before it closes the
/// connection.
///
/// [`WRITE_STALL_TIMEOUT`] doesn't cover a client that leaves its HTTP/2 flow-control window full:
/// the server isn't allowed to write any response data, and the pings it does write are answered.
/// Writing any response data to the socket restarts the wait. While there is nothing to send, because
/// a subscription is quiet or every call was cancelled, the wait is paused but not restarted. So it
/// doesn't close slow readers or quiet subscribers, and cancelling calls doesn't avoid it.
///
/// Reflection responses only count once hyper polls them, because tonic doesn't show whether a
/// reflection stream has messages queued. So a client can hold the ones that are queued behind a
/// full window for as long as it stays connected. That is acceptable because they are small: a
/// stream stops handling requests after two unread responses, which repeat the request and add about
/// 10 KB of descriptors at most. With [`MAX_DECODING_MESSAGE_SIZE`], that is about 100 KB for each
/// stream, or 6 MB for all [`MAX_CONCURRENT_STREAMS`], compared to 128 MB of `GetBlock` responses. It
/// doesn't hold a connection slot for longer either, because an idle connection also keeps its slot.
const RESPONSE_STALL_TIMEOUT: Duration = WRITE_STALL_TIMEOUT;

/// The shortest time between two checks of [`RESPONSE_STALL_TIMEOUT`]. The wait can be paused just
/// before it ends, and this keeps the server from checking it all the time until it continues.
const MIN_RESPONSE_CHECK_INTERVAL: Duration = Duration::from_millis(100);

type ServerTask = JoinHandle<Result<(), BoxError>>;

/// Indexer RPC service.
pub struct IndexerRPC<ReadStateService, Tip>
where
    ReadStateService: ReadState,
    Tip: ChainTip + Clone + Send + Sync + 'static,
{
    pub(super) read_state: ReadStateService,
    pub(super) chain_tip_change: Tip,
    pub(super) mempool_change: MempoolTxSubscriber,
    /// One permit per `get_block_range` stream the server may serve at once.
    pub(super) block_range_permits: Arc<Semaphore>,
    /// One permit per state read the server may run at once for `get_block` calls, and to start
    /// `get_block_range` streams.
    pub(super) read_permits: Arc<Semaphore>,
}

impl<ReadStateService, Tip> IndexerRPC<ReadStateService, Tip>
where
    ReadStateService: ReadState,
    Tip: ChainTip + Clone + Send + Sync + 'static,
{
    /// Creates a new [`IndexerRPC`] for the indexer gRPC server.
    pub(super) fn new(
        read_state: ReadStateService,
        chain_tip_change: Tip,
        mempool_change: MempoolTxSubscriber,
    ) -> Self {
        Self {
            read_state,
            chain_tip_change,
            mempool_change,
            block_range_permits: Arc::new(Semaphore::new(MAX_BLOCK_RANGE_STREAMS)),
            read_permits: Arc::new(Semaphore::new(MAX_CALL_READS)),
        }
    }
}

/// Server-wide limits of the indexer gRPC server, which tests can shorten.
#[derive(Clone, Copy, Debug)]
pub(super) struct ServerLimits {
    pub(super) max_connections: usize,
    pub(super) handshake_timeout: Duration,
    pub(super) request_timeout: Duration,
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            max_connections: MAX_CONNECTIONS,
            handshake_timeout: HANDSHAKE_TIMEOUT,
            request_timeout: REQUEST_TIMEOUT,
        }
    }
}

/// Initializes the indexer RPC server
pub async fn init<ReadStateService, Tip>(
    listen_addr: SocketAddr,
    read_state: ReadStateService,
    chain_tip_change: Tip,
    mempool_change: MempoolTxSubscriber,
) -> Result<(ServerTask, SocketAddr), BoxError>
where
    ReadStateService: ReadState,
    Tip: ChainTip + Clone + Send + Sync + 'static,
{
    init_with_limits(
        listen_addr,
        read_state,
        chain_tip_change,
        mempool_change,
        ServerLimits::default(),
    )
    .await
}

/// Initializes the indexer RPC server with `limits`.
#[tracing::instrument(name = "init", skip_all)]
pub(super) async fn init_with_limits<ReadStateService, Tip>(
    listen_addr: SocketAddr,
    read_state: ReadStateService,
    chain_tip_change: Tip,
    mempool_change: MempoolTxSubscriber,
    limits: ServerLimits,
) -> Result<(ServerTask, SocketAddr), BoxError>
where
    ReadStateService: ReadState,
    Tip: ChainTip + Clone + Send + Sync + 'static,
{
    let indexer_service = IndexerRPC::new(read_state, chain_tip_change, mempool_change);

    let reflection_service = tonic_reflection::server::Builder::configure()
        .register_encoded_file_descriptor_set(crate::indexer::FILE_DESCRIPTOR_SET)
        .build_v1()
        .unwrap()
        .max_decoding_message_size(MAX_DECODING_MESSAGE_SIZE);
    // An idle reflection stream has nothing to send, see `RESPONSE_STALL_TIMEOUT`.
    let reflection_service =
        MapResponseLayer::new(|mut response: http::Response<tonic::body::Body>| {
            response.extensions_mut().insert(TracksQueue);
            response
        })
        .named_layer(reflection_service);

    tracing::info!("Trying to open indexer RPC endpoint at {}...", listen_addr,);

    let tcp_listener = tokio::net::TcpListener::bind(listen_addr).await?;

    for method in super::methods::STREAM_METHODS {
        metrics::gauge!("indexer.grpc.streams.active", "method" => *method).increment(0.0);
    }

    let listen_addr = tcp_listener.local_addr()?;
    tracing::info!("{OPENED_RPC_ENDPOINT_MSG}{}", listen_addr);

    let connection_permits = Arc::new(Semaphore::new(limits.max_connections));
    let mut last_limit_log: Option<tokio::time::Instant> = None;
    let incoming = tcp_incoming(tcp_listener).filter_map(move |result| match result {
        Ok(socket) => {
            let Ok(permit) = connection_permits.clone().try_acquire_owned() else {
                // Dropping the socket closes the connection.
                if last_limit_log.is_none_or(|at| at.elapsed() >= CONNECTION_LIMIT_LOG_INTERVAL) {
                    last_limit_log = Some(tokio::time::Instant::now());
                    tracing::warn!(
                        max_connections = limits.max_connections,
                        "closing new indexer gRPC connections: the server is at its connection limit"
                    );
                }
                return None;
            };
            Some(Ok(IndexerConnection::new(
                socket,
                permit,
                limits.handshake_timeout,
            )))
        }
        Err(error) => Some(Err(error)),
    });

    let server_task: JoinHandle<Result<(), BoxError>> = tokio::spawn(async move {
        Server::builder()
            .max_concurrent_streams(Some(MAX_CONCURRENT_STREAMS))
            .http2_keepalive_interval(Some(HTTP2_KEEPALIVE_INTERVAL))
            .http2_keepalive_timeout(Some(HTTP2_KEEPALIVE_TIMEOUT))
            .timeout(limits.request_timeout)
            .layer(tower::layer::layer_fn(track_unsent_responses))
            .add_service(reflection_service)
            .add_service(
                IndexerServer::new(indexer_service)
                    .max_decoding_message_size(MAX_DECODING_MESSAGE_SIZE),
            )
            .serve_with_incoming(incoming)
            .await?;

        Ok(())
    });

    Ok((server_task, listen_addr))
}

/// Builds the incoming TCP stream for the indexer gRPC server with `TCP_NODELAY` enabled.
fn tcp_incoming(tcp_listener: tokio::net::TcpListener) -> TcpIncoming {
    TcpIncoming::from(tcp_listener).with_nodelay(Some(true))
}

/// Wraps `routes` so that each response's data is tracked in its connection's [`UnsentResponses`].
fn track_unsent_responses(
    routes: Routes,
) -> impl tower::Service<
    http::Request<tonic::body::Body>,
    Response = http::Response<TrackedBody<tonic::body::Body>>,
    Error = Infallible,
    Future: Send,
> + Clone {
    tower::service_fn(move |request: http::Request<tonic::body::Body>| {
        let unsent = request
            .extensions()
            .get::<ConnectionLimits>()
            .expect("tonic adds the connect info of `IndexerConnection` to every request")
            .unsent_responses
            .clone();
        let response = routes.clone().oneshot(request);
        async move { Ok(TrackedBody::wrap(response.await?, unsent)) }
    })
}

/// Shared by the RPC requests on a single accepted transport connection.
#[derive(Clone)]
pub(super) struct ConnectionLimits {
    pub(super) subscriptions: Arc<Semaphore>,
    pub(super) block_ranges: Arc<Semaphore>,
    pub(super) unsent_responses: Arc<UnsentResponses>,
}

impl ConnectionLimits {
    pub(super) fn new() -> Self {
        Self {
            subscriptions: Arc::new(Semaphore::new(MAX_ACTIVE_SUBSCRIPTIONS)),
            block_ranges: Arc::new(Semaphore::new(MAX_BLOCK_RANGE_STREAMS_PER_CONNECTION)),
            unsent_responses: UnsentResponses::new(),
        }
    }
}

/// Tracks whether a client has sent its side of the HTTP/2 handshake.
///
/// h2 doesn't wait for the client's SETTINGS frame, so without this a client that never sends it
/// keeps its connection slot for as long as it answers pings.
struct ClientHandshake {
    /// Fires if the client takes too long.
    deadline: Pin<Box<Sleep>>,
    /// The connection preface and the header of the first frame, as far as they have arrived.
    opening: Vec<u8>,
    /// The number of bytes received.
    received: usize,
}

impl ClientHandshake {
    const OPENING_LEN: usize = HTTP2_PREFACE_LEN + HTTP2_FRAME_HEADER_LEN;

    fn new(timeout: Duration) -> Self {
        Self {
            deadline: Box::pin(tokio::time::sleep(timeout)),
            opening: Vec::with_capacity(Self::OPENING_LEN),
            received: 0,
        }
    }

    /// Records the next bytes from the client. Returns true once they include the preface and a
    /// whole SETTINGS frame, which has to be the first frame (RFC 9113, section 3.4).
    ///
    /// h2 checks the contents of both. If another frame comes first, this never returns true.
    fn advance(&mut self, bytes: &[u8]) -> bool {
        let missing = Self::OPENING_LEN - self.opening.len();
        self.opening
            .extend_from_slice(&bytes[..missing.min(bytes.len())]);
        self.received = self.received.saturating_add(bytes.len());

        let Some(&[len_high, len_mid, len_low, kind, flags, ..]) =
            self.opening.get(HTTP2_PREFACE_LEN..Self::OPENING_LEN)
        else {
            return false;
        };
        let payload_len =
            usize::from(len_high) << 16 | usize::from(len_mid) << 8 | usize::from(len_low);
        kind == HTTP2_SETTINGS_TYPE
            && flags & HTTP2_SETTINGS_ACK == 0
            && self.received >= Self::OPENING_LEN + payload_len
    }
}

struct IndexerConnection<S = TcpStream> {
    socket: S,
    limits: ConnectionLimits,
    /// `None` once the client has sent its side of the HTTP/2 handshake.
    handshake: Option<ClientHandshake>,
    /// Fires if the socket doesn't accept any data in time. `None` unless a write is waiting.
    write_deadline: Option<Pin<Box<Sleep>>>,
    /// The HTTP/2 frames written to the socket.
    written_frames: WrittenFrames,
    /// When to next check whether the client has stopped taking its responses.
    response_check: Pin<Box<Sleep>>,
    /// One of the server's connection slots, freed when the connection closes.
    _permit: OwnedSemaphorePermit,
}

impl<S> IndexerConnection<S> {
    fn new(socket: S, permit: OwnedSemaphorePermit, handshake_timeout: Duration) -> Self {
        Self {
            socket,
            limits: ConnectionLimits::new(),
            handshake: Some(ClientHandshake::new(handshake_timeout)),
            write_deadline: None,
            written_frames: WrittenFrames::default(),
            response_check: Box::pin(tokio::time::sleep(RESPONSE_STALL_TIMEOUT)),
            _permit: permit,
        }
    }

    /// Completes once the server has had response data to send for [`RESPONSE_STALL_TIMEOUT`]
    /// without sending any.
    fn poll_response_stall(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        while self.response_check.as_mut().poll(cx).is_ready() {
            let stalled_for = self.limits.unsent_responses.stalled_for();
            let left = RESPONSE_STALL_TIMEOUT.saturating_sub(stalled_for);
            if left.is_zero() {
                return Poll::Ready(());
            }
            // Responses don't wake the connection when they stall, but the wait can't end before
            // this, even if it is paused now and continues straight away.
            let next_check = Instant::now() + left.max(MIN_RESPONSE_CHECK_INTERVAL);
            self.response_check.as_mut().reset(next_check);
        }
        Poll::Pending
    }

    /// Records progress if the `written` bytes contain response data.
    fn record_written(&mut self, written: &[u8]) {
        if self.written_frames.advance(written) {
            self.limits.unsent_responses.record_progress();
        }
    }

    /// Returns the `result` of a write, or an error if writes have made no progress for
    /// [`WRITE_STALL_TIMEOUT`].
    fn check_write_progress(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        if result.is_ready() {
            self.write_deadline = None;
            return result;
        }
        let deadline = self
            .write_deadline
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(WRITE_STALL_TIMEOUT)));
        deadline.as_mut().poll(cx).map(|()| {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the client didn't read any data in time",
            ))
        })
    }
}

impl<S> Connected for IndexerConnection<S> {
    type ConnectInfo = ConnectionLimits;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.limits.clone()
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for IndexerConnection<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        // h2 reads until there is nothing left to read whenever it isn't waiting to write, so this
        // is polled whenever the write timeout isn't running.
        if this.poll_response_stall(cx).is_ready() {
            tracing::info!(
                timeout = ?RESPONSE_STALL_TIMEOUT,
                "closing an indexer gRPC connection: the client took no response data"
            );
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the client didn't take any response data in time",
            )));
        }
        let Some(handshake) = this.handshake.as_mut() else {
            return Pin::new(&mut this.socket).poll_read(cx, buf);
        };
        if handshake.deadline.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the client didn't complete the HTTP/2 handshake in time",
            )));
        }

        let filled = buf.filled().len();
        let result = Pin::new(&mut this.socket).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = result {
            if handshake.advance(&buf.filled()[filled..]) {
                this.handshake = None;
            }
        }
        result
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for IndexerConnection<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.socket).poll_write(cx, buf);
        if let Poll::Ready(Ok(len)) = result {
            this.record_written(&buf[..len]);
        }
        this.check_write_progress(cx, result)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.socket).poll_write_vectored(cx, bufs);
        if let Poll::Ready(Ok(mut left)) = result {
            for buf in bufs {
                let len = left.min(buf.len());
                this.record_written(&buf[..len]);
                left -= len;
            }
        }
        this.check_write_progress(cx, result)
    }

    fn is_write_vectored(&self) -> bool {
        self.socket.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().socket).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().socket).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        net::{Ipv4Addr, SocketAddr},
        sync::Arc,
        time::Duration,
    };

    use tokio::{
        io::{duplex, AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::Semaphore,
        time::{sleep, timeout, Instant},
    };
    use tokio_stream::StreamExt;

    use super::{tcp_incoming, IndexerConnection, HANDSHAKE_TIMEOUT};

    #[tokio::test]
    async fn indexer_grpc_tcp_incoming_enables_nodelay() {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("ephemeral loopback port is bindable");
        let addr = listener
            .local_addr()
            .expect("bound listener always has a local address");
        let mut incoming = tcp_incoming(listener);

        let (client, accepted) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(TcpStream::connect(addr), incoming.next())
        })
        .await
        .expect("loopback connect and accept complete within timeout");

        let _client = client.expect("loopback connection to bound listener succeeds");
        let stream = accepted
            .expect("listener yields the accepted connection")
            .expect("loopback accept succeeds");

        assert!(
            stream
                .nodelay()
                .expect("accepted TCP stream supports reading TCP_NODELAY"),
            "indexer gRPC server must enable TCP_NODELAY on accepted sockets"
        );
    }

    /// A client that reads a little every 30 seconds keeps its connection for as long as it does
    /// that, and loses it 90 seconds after it stops.
    #[tokio::test(start_paused = true)]
    async fn only_writes_without_any_progress_time_out() {
        const READS: u32 = 10;
        const READ_INTERVAL: Duration = Duration::from_secs(30);

        // An in-memory socket, because the paused clock doesn't wait for the kernel's TCP timers. Its
        // buffer is smaller than a read, so each read makes room for another write.
        let (mut client, socket) = duplex(8 * 1024);

        let permit = Arc::new(Semaphore::new(1))
            .try_acquire_owned()
            .expect("a new semaphore has a free permit");
        let mut connection = IndexerConnection::new(socket, permit, HANDSHAKE_TIMEOUT);

        let start = Instant::now();
        let write = async {
            loop {
                if let Err(error) = connection.write_all(&[0; 1024]).await {
                    return (error.kind(), start.elapsed());
                }
            }
        };
        let read = async {
            let mut data = vec![0; 32 * 1024];
            for _ in 0..READS {
                sleep(READ_INTERVAL).await;
                client.read_exact(&mut data).await.expect("still open");
            }
            // Keep the socket open without reading from it.
            std::future::pending::<()>().await;
        };
        let (kind, elapsed) = timeout(Duration::from_secs(3600), async {
            tokio::select! {
                result = write => result,
                () = read => unreachable!("the reader never finishes"),
            }
        })
        .await
        .expect("a write that makes no progress fails");

        assert_eq!(kind, io::ErrorKind::TimedOut);
        let expected = READ_INTERVAL * READS + Duration::from_secs(90);
        assert!(
            elapsed >= expected && elapsed <= expected + Duration::from_secs(1),
            "expected {expected:?}, got {elapsed:?}"
        );
    }
}
