//! A tonic RPC server for Zebra's indexer API.

use std::{
    future::Future,
    io,
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinHandle,
    time::Sleep,
};
use tokio_stream::StreamExt;
use tonic::transport::{
    server::{Connected, TcpIncoming},
    Server,
};
use tower::BoxError;
use zebra_chain::chain_tip::ChainTip;
use zebra_node_services::mempool::MempoolTxSubscriber;
use zebra_state::ReadState;

use crate::{
    indexer::{
        indexer_server::IndexerServer,
        methods::{MAX_BLOCK_RANGE_STREAMS, MAX_BLOCK_RANGE_STREAMS_PER_CONNECTION},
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
pub(super) const MAX_CONNECTIONS: usize = 32;

/// How often the server logs that it is closing connections over the limit.
const CONNECTION_LIMIT_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// How long a new connection has to send the HTTP/2 connection preface. After that, keepalive only
/// closes peers that stop answering pings, so an idle HTTP/2 client keeps its slot.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the server waits for a request to arrive and its handler to start a response. A
/// streaming response can then run for as long as its own rules allow.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The length of the HTTP/2 client connection preface, `PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n`.
const HTTP2_PREFACE_LEN: usize = 24;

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
const HTTP2_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);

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

/// Shared by the RPC requests on a single accepted transport connection.
#[derive(Clone)]
pub(super) struct ConnectionLimits {
    pub(super) subscriptions: Arc<Semaphore>,
    pub(super) block_ranges: Arc<Semaphore>,
}

impl ConnectionLimits {
    pub(super) fn new() -> Self {
        Self {
            subscriptions: Arc::new(Semaphore::new(MAX_ACTIVE_SUBSCRIPTIONS)),
            block_ranges: Arc::new(Semaphore::new(MAX_BLOCK_RANGE_STREAMS_PER_CONNECTION)),
        }
    }
}

struct IndexerConnection {
    socket: TcpStream,
    limits: ConnectionLimits,
    /// Fires if the client hasn't sent the HTTP/2 preface in time. `None` once it has.
    handshake_deadline: Option<Pin<Box<Sleep>>>,
    /// The number of bytes read before the handshake deadline was cleared.
    handshake_bytes: usize,
    /// One of the server's connection slots, freed when the connection closes.
    _permit: OwnedSemaphorePermit,
}

impl IndexerConnection {
    fn new(socket: TcpStream, permit: OwnedSemaphorePermit, handshake_timeout: Duration) -> Self {
        Self {
            socket,
            limits: ConnectionLimits::new(),
            handshake_deadline: Some(Box::pin(tokio::time::sleep(handshake_timeout))),
            handshake_bytes: 0,
            _permit: permit,
        }
    }
}

impl Connected for IndexerConnection {
    type ConnectInfo = ConnectionLimits;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.limits.clone()
    }
}

impl AsyncRead for IndexerConnection {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let Some(deadline) = this.handshake_deadline.as_mut() else {
            return Pin::new(&mut this.socket).poll_read(cx, buf);
        };
        if deadline.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the client didn't send the HTTP/2 preface in time",
            )));
        }

        let filled = buf.filled().len();
        let result = Pin::new(&mut this.socket).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = result {
            this.handshake_bytes += buf.filled().len() - filled;
            if this.handshake_bytes >= HTTP2_PREFACE_LEN {
                this.handshake_deadline = None;
            }
        }
        result
    }
}

impl AsyncWrite for IndexerConnection {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().socket).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().socket).poll_write_vectored(cx, bufs)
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
        net::{Ipv4Addr, SocketAddr},
        time::Duration,
    };

    use tokio::net::{TcpListener, TcpStream};
    use tokio_stream::StreamExt;

    use super::tcp_incoming;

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
}
