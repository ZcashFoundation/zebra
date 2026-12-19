# Zebra 8.1.0

Added the `GetBlockRange` method to the indexer gRPC service. It streams the finalized blocks in an inclusive height range, in the same encoding as `GetBlock`, read from the stored block bytes. The server serves at most 8 streams at once on each connection, and 16 across all connections. The method is unstable, and can change in the next release.

[Full changelog](https://github.com/ZcashFoundation/zebra/blob/v8.1.0/CHANGELOG.md) · [All commits (`v8.0.1...v8.1.0`)](https://github.com/ZcashFoundation/zebra/compare/v8.0.1...v8.1.0)

> [!IMPORTANT]
> Zebra 8.1.0 stops on Mainnet after block **3,777,123**. Upgrade again before then. Zebra starts warning about 7 days before the cutoff.

**Upgrade path**

If you run a version older than [v8.0.1](https://github.com/ZcashFoundation/zebra/releases/tag/v8.0.1), check the intervening releases for upgrade steps.

## Impact by role

| Setup | Replace and restart? | Summary |
|---|---|---|
| **Docker operators who run `zfnd/zebra:edge`** | **No, change setup first** | Stopped updating the `edge` tag on Docker Hub. Pre-releases are still published under their exact version. |

## What you need to do

### Change setup first

- If you run `zfnd/zebra:edge`, switch to `zfnd/zebra:latest` or an exact version tag. The `edge` tag no longer receives updates.

## Notable changes

- Added `initial_block_download_complete` to `getblockchaininfo` and stopped wall-clock extrapolation of `estimatedheight` once initial block download completes, matching `zcashd`. Like in `zcashd`, the field stays `true` for the rest of the process lifetime even if the node later falls behind, so use `verificationprogress` to detect that ([#12643](https://github.com/ZcashFoundation/zebra/issues/12643)).
- `getaddresstxids` now accepts an optional `chainInfo` boolean in request objects; when `true`, it returns `{"txids", "hash", "height"}`, where `hash` and `height` come from the same chain snapshot as the results for transparent addresses and post-quantum lookup strings ([#12575](https://github.com/ZcashFoundation/zebra/issues/12575)).
- Added `rpc.requests.rejected.total`, which counts JSON-RPC HTTP requests rejected with HTTP 429, the `rpc.request.size_bytes`, `rpc.response.size_bytes`, and `rpc.batch.size` histograms, and the indexer gRPC metrics `indexer.grpc.request.duration_seconds` and `indexer.grpc.streams.active`, by `method`. The `RPCOverloaded` alert now uses the new counter.
- `getaddressbalance` now accepts an optional `chainInfo` boolean in request objects; when `true`, it returns `hash` and `height` from the same chain snapshot as `balance` and `received`, including the balances of post-quantum lookup strings ([#12663](https://github.com/ZcashFoundation/zebra/issues/12663)).
- `getblockchaininfo`, `getinfo` and `getdifficulty` are faster. `size_on_disk` is now a cached estimate, refreshed about every 30 seconds. On Testnet, `difficulty` no longer applies the wall-clock minimum-difficulty rule, which matches `zcashd` in `getblockchaininfo` and `getdifficulty`. On an empty state, `getblockchaininfo` and `getinfo` report a `difficulty` of `1.0`.

## Full changelog

<details>
<summary><strong>Install, Containers &amp; Dependencies (1)</strong></summary>

- Stopped updating the `edge` tag on Docker Hub. Pre-releases are still published under their exact version.

</details>

<details>
<summary><strong>Node Operations (18)</strong></summary>

- Added the `GetBlockRange` method to the indexer gRPC service. It streams the finalized blocks in an inclusive height range, in the same encoding as `GetBlock`, read from the stored block bytes. The server serves at most 8 streams at once on each connection, and 16 across all connections. The method is unstable, and can change in the next release.
- Added `initial_block_download_complete` to `getblockchaininfo` and stopped wall-clock extrapolation of `estimatedheight` once initial block download completes, matching `zcashd`. Like in `zcashd`, the field stays `true` for the rest of the process lifetime even if the node later falls behind, so use `verificationprogress` to detect that ([#12643](https://github.com/ZcashFoundation/zebra/issues/12643)).
- `getaddresstxids` now accepts an optional `chainInfo` boolean in request objects; when `true`, it returns `{"txids", "hash", "height"}`, where `hash` and `height` come from the same chain snapshot as the results for transparent addresses and post-quantum lookup strings ([#12575](https://github.com/ZcashFoundation/zebra/issues/12575)).
- Added `rpc.requests.rejected.total`, which counts JSON-RPC HTTP requests rejected with HTTP 429, the `rpc.request.size_bytes`, `rpc.response.size_bytes`, and `rpc.batch.size` histograms, and the indexer gRPC metrics `indexer.grpc.request.duration_seconds` and `indexer.grpc.streams.active`, by `method`. The `RPCOverloaded` alert now uses the new counter.
- `getaddressbalance` now accepts an optional `chainInfo` boolean in request objects; when `true`, it returns `hash` and `height` from the same chain snapshot as `balance` and `received`, including the balances of post-quantum lookup strings ([#12663](https://github.com/ZcashFoundation/zebra/issues/12663)).
- `getblockchaininfo`, `getinfo` and `getdifficulty` are faster. `size_on_disk` is now a cached estimate, refreshed about every 30 seconds. On Testnet, `difficulty` no longer applies the wall-clock minimum-difficulty rule, which matches `zcashd` in `getblockchaininfo` and `getdifficulty`. On an empty state, `getblockchaininfo` and `getinfo` report a `difficulty` of `1.0`.
- Capped incoming indexer gRPC request decoding at 16 KiB, raised the per-connection concurrent HTTP/2 stream limit from 20 to 64, and capped active streaming subscriptions per connection at 20.
- `getaddresstxids` now reads a height range that reaches past the chain tip up to the tip of the state snapshot it reads, instead of the tip the RPC server last saw. It returns a `state tip changed repeatedly` error if `start` is above the chain tip and the tip keeps moving during the request.
- Replaced the `dnsseed.z.cash` and `dnsseed.testnet.z.cash` default DNS seeders with `mainnet.zodl.com` and `dnsseed.testnet.zodl.com`. Configs that still list the z.cash seeders keep working, because those names now resolve to the Zodl seeders, but the `seed` label of `zcash.net.peers.initial` now reports them as `custom`, so update dashboards and alerts that filter on the z.cash seed labels.
- The indexer gRPC server now accepts at most 32 connections at once, closes connections that don't complete the HTTP/2 handshake within 10 seconds or accept no data for 90 seconds while the server has some to write, waits 60 seconds instead of 10 for an answer to a keepalive ping, runs at most 64 block lookups at once, and fails calls with `CANCELLED` if the request body doesn't arrive and the handler doesn't start a response within 30 seconds of the server receiving the request headers.
- The indexer gRPC method `GetBlock` now fails with `FAILED_PRECONDITION` for a block whose body isn't stored, and with `DATA_LOSS` for a corrupt block, like `GetBlockRange`. Before, it returned `UNAVAILABLE` in both cases, like for a temporary failure, so clients that match on `UNAVAILABLE` or on the old message need to handle the new statuses.
- Fixed indexer gRPC stream tasks and non-finalized block listeners leaking when clients disconnect before an upstream event arrives, and reported lagged `MempoolChange` subscriptions with gRPC `ABORTED` instead of falsely reporting a closed channel.
- `getaddressbalance`, `getaddresstxids` and `getaddressutxos` now read transparent addresses and post-quantum lookup strings from the same chain snapshot. Before, a request that named both kinds could combine two chains if `invalidateblock` and `reconsiderblock`, or two `preciousblock` calls, switched the best chain away and back during the call, or if a standalone `zebra-rpc` caught up with Zebra's state between the reads ([#12840](https://github.com/ZcashFoundation/zebra/issues/12840)).
- Stopped logging that Zebra has not synced to the chain tip once a second at info level during initial sync
- Stopped printing a full backtrace for each timed-out tip request in debug logs when library backtraces are enabled, which made up most of the log at the chain tip
- Fixed `rpc.active_requests` staying raised after a JSON-RPC request is cancelled.
- `getblockchaininfo` reports a `verificationprogress` of `0.0` instead of `NaN` at genesis when the block time is ahead of the local clock.
- Clients of the indexer gRPC server that stopped reading their responses but still answered keepalive pings could hold a connection slot and about 128 MB of unread `GetBlock` responses each, for as long as they liked. The server now closes a connection when it has response data to send but can't send any of it for 90 seconds, even if the client keeps making and cancelling calls.

</details>
