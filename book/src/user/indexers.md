# Running Zebra for Indexers

Zebra can serve as the validator backend for Zcash indexers such as
[Zaino](https://github.com/zingolabs/zaino), [Zallet](./zallet.md), or custom
gRPC and JSON-RPC indexers. This guide covers the RPC endpoints, concurrency
limits, open file descriptor limits, and security boundaries to configure on
`zebrad`.

If you are deploying Zallet specifically, also see
[Running Zallet with Zebra](./zallet.md) for Zallet's database-format matching
and three-connection requirements.

If you are writing a client, see
[Writing an Indexer gRPC Client](./indexer-grpc-clients.md).

## Configure RPC endpoints

Both RPC servers are disabled by default. Enable the endpoints your indexer
needs in the `[rpc]` section of `zebrad.toml`:

- `listen_addr`: HTTP JSON-RPC server (recommended ports: `127.0.0.1:8232` on
  Mainnet, `127.0.0.1:18232` on Testnet).
- `indexer_listen_addr`: gRPC indexer server (for example `127.0.0.1:8230`),
  which streams chain-tip updates, non-finalized blocks, and mempool changes.

Example configuration for Mainnet on loopback:

```toml
[rpc]
listen_addr = '127.0.0.1:8232'
indexer_listen_addr = '127.0.0.1:8230'
```

If your indexer reads Zebra's spending-transaction index directly from disk,
compile `zebrad` with the `indexer` Cargo feature:

```sh
cargo install --features="default-release-binaries indexer" --locked --git https://github.com/ZcashFoundation/zebra zebrad
```

Programs that read the database with `zebra-state`'s `indexer` feature get an
error when they open a database without this index. A successful open does not
mean the index is complete: while Zebra is building or removing it, a spent
output can look unspent.

Official Zebra release binaries and published Docker images do not enable the
`indexer` feature. For custom Docker builds, pass
`--build-arg FEATURES="default-release-binaries indexer"` as described in
[Building with Custom Features](./docker.md#building-with-custom-features).

### JSON-RPC authentication

JSON-RPC cookie authentication (`enable_cookie_auth = true`) is enabled by
default on `listen_addr`. Zebra writes a random cookie to `<cookie_dir>/.cookie`
at startup (`[rpc] cookie_dir`, which defaults to Zebra's cache directory).

If your indexer cannot read the cookie file or connects over a private network,
configure [static credentials](./rpc-security.md#static-credentials) with `rpc_user`
and `rpc_password_file`. Configuring static credentials disables cookie
generation.

Avoid disabling authentication. If you must, read
[Securing the RPC Server](./rpc-security.md) first.

## Security boundaries

Exposing Zebra's RPC ports on untrusted interfaces lets any reachable client
query your node's state, consume RPC capacity, or read and modify traffic in
transit.

- **JSON-RPC (`listen_addr`):** Cookie and static HTTP Basic authentication
  apply only to `listen_addr`. HTTP Basic authentication sends credentials
  unencrypted with every request, so keep `listen_addr` on loopback or an
  isolated private network, or terminate TLS in front of it.
- **Indexer gRPC (`indexer_listen_addr`):** This port serves plaintext HTTP/2
  with no TLS and no authentication. Cookie and HTTP Basic authentication do not
  apply to it. Bind `indexer_listen_addr` to a loopback address (`127.0.0.1`) or
  an isolated private network interface, and never expose it to untrusted
  networks.

## Recover a live mempool view

`MempoolChange` has no initial snapshot or replay. If your indexer falls
behind and misses updates, Zebra sends the messages already queued for it
and ends the stream with `ABORTED`. A stalled client can receive
`DEADLINE_EXCEEDED`, and a publisher shutdown can produce `UNAVAILABLE`.

On startup or whenever the stream ends, stop serving the old view and rebuild
from the same Zebra node. Wait for its mempool to activate. During initial
sync, the default `getrawmempool` call can return an empty list before the
mempool is active.

1. Subscribe to `ChainTipChange` and `MempoolChange`. Start buffering mempool
   changes in a bounded queue.
2. Read the best block hash with JSON-RPC `getbestblockhash` before and after
   fetching the current transaction IDs with `getrawmempool`.
3. Build a replacement set from those IDs. Apply buffered changes in order,
   inserting `ADDED` IDs and removing `MINED` and `INVALIDATED` IDs. Ignore
   duplicate insertions and removals of absent IDs.
4. If the tip changed, either stream ended, or the queue lost updates,
   discard the partial view and retry with backoff. Otherwise, publish the
   replacement and keep applying changes.

Refresh on tip changes. A chain reset can clear the mempool and recheck
transactions without reporting each removal. The snapshot and stream have
no shared sequence number, so reconcile periodically even at a stable tip.
A transaction that entered and left during a gap may never appear.

## Concurrency and open file limits

### Indexer gRPC streams

The indexer gRPC server accepts up to `32` connections at once, and closes
further ones straight away. A new connection has 10 seconds to complete the HTTP/2
handshake. Once the server has received a request's headers, the request body has
to arrive and the handler has to start a response within 30 seconds, or the call
fails with `CANCELLED`. The time taken to send the headers doesn't count, and a
streaming response can run for longer once it has started. The server runs up to
`64` block lookups at once across all connections, and further `GetBlock` and
`GetBlockRange` calls wait for one to finish within the same 30 seconds. It
applies these limits to each connection:

- **HTTP/2 streams:** up to `64` concurrent streams, so a client can pipeline
  many `GetBlock` requests on one connection.
- **Subscriptions:** up to `20` active `ChainTipChange`, `NonFinalizedStateChange`,
  and `MempoolChange` subscriptions. Further subscription calls fail with
  `RESOURCE_EXHAUSTED` until an existing subscription ends. Open more
  connections if you need more subscriptions.
- **Block ranges:** up to `8` active `GetBlockRange` streams, and `16` across all
  connections. Further calls fail with `RESOURCE_EXHAUSTED`. After 60 seconds of
  backpressure, because the client isn't reading fast enough, a stream loses its
  server-wide slot and ends with `DEADLINE_EXCEEDED`: resume from the height
  after the last block received. It still counts towards the connection's limit
  until the client reads to its end or cancels it. A client that takes a block at
  least every 60 seconds keeps its slot. Streams on one connection share its
  flow-control window, so unread streams can stall the others. `GetBlockRange` is
  unstable, and can change in the next release.
- **Request size:** encoded request messages larger than 16 KiB are rejected
  with `OUT_OF_RANGE` before the request is processed.

The server also sends an HTTP/2 keepalive ping after 30 seconds without a
request, and closes the connection if the client doesn't answer within 60
seconds. It closes a connection that accepts no data for 90 seconds while the
server has some to write. A ping waits behind the data already sent, so a client
with large HTTP/2 windows, such as tonic's defaults, needs to read at least about
100 KB/s to answer in time; on a slower link, use windows of 1 MiB or less.

A client that answers pings also has to keep taking its responses. If the server
has response data to send but the client's HTTP/2 flow-control window stays full,
so that it can't send any response data on the connection for 90 seconds, the
server closes the connection. Cancelling calls doesn't restart the wait, even if
you cancel all of them. Quiet subscriptions are not affected, and neither is an
idle reflection stream that hasn't sent anything yet. Once part of a reflection
response is sent and the rest is blocked by a full window, the same 90-second
limit applies. Slow readers are not affected if they make room in the window at
least every 90 seconds. Some clients only do that after reading half of it, which
takes about 6 KB/s with a 1 MiB window. If your indexer can pause for that long,
be ready to reconnect.

Read or cancel every call. The server keeps unread responses in memory: up to
about 128 MB of `GetBlock` responses for each connection, or about 4 GB for all
`32`. Each unread `NonFinalizedStateChange` subscription can hold another 64
blocks. The 90-second limit only closes a connection that takes no response data
at all, so a client that keeps reading one stream can hold its other unread
responses for longer.

A subscription's slot is released when the client cancels it, reads
it to the end, or the connection closes. The server has no authentication, so a
client that can connect can also hold every connection slot: bind it to a
loopback or private address.

### Open file descriptors

At startup, `zebrad` tries to raise its soft open file descriptor limit to
`16_384` (`IDEAL_OPEN_FILE_LIMIT`). Zebra allocates half of its available file
descriptors (after a small fixed reserve) to RocksDB, leaving the remainder for
peer connections and RPC sockets.

The shipped
[systemd unit](https://github.com/ZcashFoundation/zebra/blob/main/zebrad/systemd/zebrad.service)
sets `LimitNOFILE=65536`. If you run many concurrent clients against `zebrad`,
raise your service, shell, or container `nofile` limit so RocksDB and incoming
sockets do not exhaust the process file descriptor limit.

## Direct database access

Indexers that open Zebra's RocksDB state directory directly must run on the same
machine as `zebrad` with read access to `state.cache_dir`.

Direct readers use the `zebra-state` crate and can only read the database format
version they support. Keep your indexer and `zebrad` on compatible versions, and
upgrade direct readers together with `zebrad` as described in
[Upgrading the State Database](../dev/state-db-upgrades.md).

## Observability and health checks

- Enable [Zebra Metrics](./metrics.md) to monitor RPC latency
  (`rpc.request.duration_seconds`) and file descriptor headroom
  (`process_open_fds` against `process_max_fds`).
- Enable [Zebra Health Endpoints](./health.md) (`/healthy` and `/ready`) for
  load balancers, container probes, and waiting until `zebrad` is synced to the
  tip before routing indexer traffic.
