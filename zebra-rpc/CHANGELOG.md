# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org).

## [26.0.0] - 2026-12-22

### Breaking Changes

- The generated `indexer::indexer_server::Indexer` trait has a new required `get_block_range` method and `GetBlockRangeStream` associated type. Implementers of the trait must add them.
- `client::GetBlockchainInfoResponse::new` takes a new `initial_block_download_complete: bool` parameter after `blocks`. ([#12643](https://github.com/ZcashFoundation/zebra/issues/12643))
- Changed `methods::{Rpc, RpcServer}::get_address_tx_ids` to return `Result<GetAddressTxIdsResponse>` instead of `Result<Vec<String>>`. Match on `GetAddressTxIdsResponse::TxIds` for requests without `chainInfo`.

### Added

- Added the `GetBlockRange` indexer gRPC method, with the `indexer::BlockRangeRequest` and `indexer::BlockAndHeight` messages, and `indexer::indexer_client::IndexerClient::get_block_range`.
- Added `client::GetBlockchainInfoResponse::initial_block_download_complete` for the `initial_block_download_complete` field of `getblockchaininfo` responses. Responses from older nodes that omit the field deserialize as `false`. ([#12643](https://github.com/ZcashFoundation/zebra/issues/12643))
- Added `GetAddressTxIdsRequest::with_chain_info`, `GetAddressTxIdsRequest::chain_info`, and `client::{GetAddressTxIdsResponse, GetAddressTxIdsResponseObject}` for `getaddresstxids` `chainInfo` support.
- Added `rpc.requests.rejected.total`, which counts JSON-RPC HTTP requests rejected with HTTP 429, the `rpc.request.size_bytes`, `rpc.response.size_bytes`, and `rpc.batch.size` histograms, and the indexer gRPC metrics `indexer.grpc.request.duration_seconds` and `indexer.grpc.streams.active`, by `method`.
- Added `GetAddressBalanceRequest::{new_with_chain_info, with_chain_info, chain_info}` and `GetAddressBalanceResponse::{with_chain_info, tip_hash, tip_height}` for `getaddressbalance` `chainInfo` support.

### Changed

- `chain_tip_difficulty` now reads `ReadRequest::BestChainNextDifficulty` instead of `ReadRequest::ChainInfo`. With `should_use_default`, it returns `1.0` on an empty state. It returns any state error, whatever `should_use_default` is.
- Capped incoming indexer gRPC request decoding at 16 KiB, raised the per-connection concurrent HTTP/2 stream limit from 20 to 64, and capped active streaming subscriptions per connection at 20.
- Required h2 0.4.21 or later so higher indexer gRPC stream concurrency doesn't trigger HTTP/2 disconnects.
- The indexer gRPC server now accepts at most 32 connections at once, closes connections that don't complete the HTTP/2 handshake within 10 seconds or accept no data for 90 seconds while the server has some to write, waits 60 seconds instead of 10 for an answer to a keepalive ping, runs at most 64 block lookups at once, and fails calls with `CANCELLED` if the request body doesn't arrive and the handler doesn't start a response within 30 seconds of the server receiving the request headers.
- The indexer gRPC method `GetBlock` now fails with `FAILED_PRECONDITION` for a block whose body isn't stored, and with `DATA_LOSS` for a corrupt block, like `GetBlockRange`. Before, it returned `UNAVAILABLE` in both cases, like for a temporary failure, so clients that match on `UNAVAILABLE` or on the old message need to handle the new statuses.

### Fixed

- Fixed indexer gRPC stream tasks leaking on client disconnect before an upstream event arrives, bounded terminal error status sends, and reported lagged `MempoolChange` subscriptions with gRPC `ABORTED` instead of `UNAVAILABLE`.
- Fixed `RpcImpl::get_address_balance`, `get_address_tx_ids` and `get_address_utxos` so they read transparent addresses and post-quantum lookup strings from the same state snapshot and retry when the snapshots disagree, instead of comparing the best chain tip before and after the reads ([#12840](https://github.com/ZcashFoundation/zebra/issues/12840)).
- `check_synced_to_tip()` now logs at debug level instead of info, so callers that poll it don't flood the logs
- Indexer gRPC streams now end with an `INTERNAL` status instead of a clean end of stream when the server task feeding them exits or panics without reporting a status
- Fixed `rpc.active_requests` staying raised after a JSON-RPC request is cancelled.
- Clients of the indexer gRPC server that stopped reading their responses but still answered keepalive pings could hold a connection slot and about 128 MB of unread `GetBlock` responses each, for as long as they liked. The server now closes a connection when it has response data to send but can't send any of it for 90 seconds, even if the client keeps making and cancelling calls.

## [25.0.0] - 2026-12-15

### Breaking Changes

- Added the required `RpcServer::precious_block` method for equal-work tip selection; downstream trait implementations must implement it.
- Updated `zcash_keys` to 0.18.0, whose `address::Address` is returned by `MinerParams::addr`, `zcash_address` to 0.15.0, whose `ZcashAddress` is in `config::mining::Config`, and `zcash_protocol` to 0.12.0, whose `MemoBytes` is returned by `MinerParams::memo`.

### Added

- Select an equal-work tip through the `RpcServer::precious_block` RPC method.
- Added the `shieldedPoolFreezes` field to the `getblockchaininfo` response, omitted when no shielded pool has a freeze height. Block templates leave out transactions in frozen pools, and their coinbase transaction skips miner address receivers in frozen pools. Added `RpcImpl::with_shielded_pool_freezes`, `GetBlockTemplateHandler::with_shielded_pool_freezes`, `GetBlockchainInfoResponse::with_shielded_pool_freezes`, and `MinerParams::first_height_frozen_pools_leave_without_receiver`.
- Added `MinerParams::pq_receiver`. `TransactionTemplate::new_coinbase` pays a post-quantum (PQ) receiver of the miner address from NU8, and `MinerParams::new` rejects a PQ receiver whose signature scheme the consensus rules don't define.
- Added `methods::parse_zcash_address`, which parses an address string from an untrusted source in linear time, and its length bound `methods::MAX_NON_UNIFIED_ADDRESS_STRING_LEN`. Exported the `methods::validate_address` and `methods::z_validate_address` functions.

### Changed

- Moved `ShieldedPool` to `zebra_chain::shielded_pool`. `methods::types::get_block_template::ShieldedPool` re-exports it, and it now also implements `Hash`, `Ord` and `PartialOrd`.
- Included post-quantum transparent inputs when computing BIP 22 transaction depends arrays in getblocktemplate.

### Fixed

- Fixed `getblocksubsidy` to return `"fundingstreams": []` when no direct funding streams are active, so mining pools can always iterate the field.

### Security

- Fixed a denial of service where one request with a very long address string took time quadratic in its length. It affected the lightwalletd gRPC address methods and the `validateaddress`, `z_validateaddress`, `z_converttex`, `generatetoaddress`, `getaddressbalance`, `getaddresstxids` and `getaddressutxos` RPCs, which now reject over-long strings without Base58-decoding them ([GHSA-7vxv-9632-vrcj](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-7vxv-9632-vrcj)).

## [24.0.0] - 2026-12-11

### Breaking Changes

- Updated `zcash_keys` to 0.18.0-pre.1, whose `address::Address` is returned by `MinerParams::addr`, `zcash_address` to 0.15.0-pre.1, whose `ZcashAddress` is in `config::mining::Config`, and `zcash_protocol` to 0.12.0-pre.1, whose `MemoBytes` is returned by `MinerParams::memo`. The `authdigest` of a V7 transaction with transparent or post-quantum inputs changes in `getrawtransaction`, `getblock` and `getblocktemplate`, following the updated [ZIP 248](https://zips.z.cash/zip-0248).

### Fixed

- Rejected trailing bytes after a transaction in `sendrawtransaction` and lightwalletd `SendTransaction` with deserialization error code `-22` instead of silently dropping them.

## [23.0.0] - 2026-12-10

### Breaking Changes

- `getaddressbalance`, `getaddresstxids` and `getaddressutxos` accept post-quantum (PQ) lookup strings beside transparent addresses. They read the transparent and PQ indexes at one best chain tip, merge the answers in chain order, list each transaction once, and apply the 10,000 address limit, `maxEntries` and the 100,000 result limit to both kinds together. A lookup string whose scheme consensus rules do not define adds nothing, and a request that names only such strings reads no state. A PQ UTXO has the canonical lookup string as its `address`, an empty `script`, and an `outputIndex` that counts the legacy outputs first. `Utxo::address` returns the new `UtxoAddress`, which serializes as a string, and `Utxo::new` and `Utxo::into_parts` take and return it. `ValidateAddresses::valid_addresses` takes a `NetworkKind` and returns the new `ValidAddresses`. `gettxout` returns null for a PQ output, and `z_listunifiedreceivers` omits a PQ receiver.
- Updated `zcash_keys` to 0.18.0-pre.0, whose `address::Address` is returned by `MinerParams::addr`, `zcash_address` to 0.15.0-pre.0, whose `ZcashAddress` is in `config::mining::Config`, and `zcash_protocol` to 0.12.0-pre.0, whose `MemoBytes` is returned by `MinerParams::memo`.
- Changed BlockchainValuePoolBalances from a six-element array to a seven-element array. The seventh entry reports the fdldf balance. Decoding a valuePools list now requires seven entries.

### Added

- Added `pqvin` and `pqvout` to verbose v7 transaction objects, listing post-quantum transparent inputs and outputs, and `PqInput`, `PqScriptSig` and `PqOutput`; both fields are omitted when empty. At `getblock` verbosity 3, each `pqvin` entry has a `prevout` (`PqPrevout`) with the PQ coin it spends. `zebra_rpc::client` re-exports `PqInput`, `PqScriptSig`, `PqOutput`, `PqPrevout` and `UtxoAddress`.
- Added `value_pool_deltas` and `coinbase` to `client::TransactionObject` for V7 transactions ([ZIP 248](https://zips.z.cash/zip-0248)), with the types `client::ValuePoolDelta`, `CoinbaseObject`, `LockboxDeposit`, `MinerPoll` and `MinerSignal`. `TransactionObject::new` leaves them empty.
- Included Future Dev and Legal Defense Fund (FDLDF) deposits in v7 coinbase templates on custom networks with an active funding stream for it.

### Changed

- Changed `TransactionTemplate::new_coinbase()` to skip the Sapling receiver of the miner address from NU8, which the draft [ZIP 219](https://zips.z.cash/zip-0219) closes to coinbase outputs, and to return an error naming ZIP 219 when the address has no other receiver. Added `MinerParams::is_sapling_only()`.
- Changed `client::TransactionTemplate::new_coinbase` and `new_coinbase_with_parent_pools` to build a V7 coinbase transaction ([ZIP 248](https://zips.z.cash/zip-0248)) from NU8, except at a height that has lockbox disbursements.
- Raised the MSRV to 1.91.
- Allowed block templates from NU8 to include V7 transactions that remove value from circulation under ZIP 233. The template's own coinbase still removes no value.

### Fixed

- Preserved the original error code and message when `generate` or `generatetoaddress` fails in its internal `getblocktemplate` or `submitblock` call, instead of returning code -1 with a formatted `ErrorObject` string.

## [22.0.0] - 2026-12-07

### Added

- Added `ShieldedPool`, `RpcImpl::new_with_options` and `MinerParams::has_receiver_outside`, for the shielded pools that the coinbase transactions this node builds must not pay into.

### Changed

- Served `getblock` verbosity 0, `getrawtransaction` verbosity 0, and indexer gRPC `GetBlock` from stored raw bytes via `ReadRequest::RawBlock` and `ReadRequest::AnyChainRawTransaction`, and switched `z_gettreestate` to `ReadRequest::BlockHeader` while returning "the requested block is not in the main chain" if an active pool tree is missing after its header.
- Enabled `TCP_NODELAY` on the indexer and lightwalletd gRPC servers to avoid Nagle and delayed-ACK stalls on small RPC responses.
- Use table-driven hex encoding for RPC block and transaction responses and verbose transaction byte fields, and serialize each transaction once when building `TransactionObject` without changing RPC output or errors.
- Forwarded canonical JSON-RPC 2.0 requests and their responses through the HTTP compatibility middleware unchanged, and converted JSON-RPC 1.0 responses by splicing only their head and tail instead of re-parsing large results.

## [21.0.0] - 2026-12-01

### Breaking Changes

- `client::GetBlockchainInfoResponse::new` and `methods::BlockObject::new` take a new `nsm_value_balance: Option<GetBlockchainInfoBalance>` parameter after `value_pools`. ([#12325](https://github.com/ZcashFoundation/zebra/pull/12325))
- Added optional static credentials to `config::rpc::Config`, with the public `config::rpc::RedactedString` password type and `config::rpc::StaticCredentialsError` validation error. Update exhaustive struct literals with the new fields or use `..Default::default()`. ([#12403](https://github.com/ZcashFoundation/zebra/pull/12403))
- Added a mempool change subscriber parameter to `RpcImpl::spawn_block_template_updater`, so the block template updater can rebuild templates when the mempool verifies a transaction.

### Added

- Added `client::GetBlockchainInfoBalance::nsm`, which builds the Network Sustainability Mechanism (NSM) value balance entry for a network and height, `monitored` from the block before NU7 activation, and the `client::GetBlockchainInfoResponse::nsm_value_balance` and `methods::BlockObject::nsm_value_balance` accessors for the `nsmValueBalance` field of `getblockchaininfo` and verbose `getblock` responses. The accessors return `None` for responses from nodes that do not report `nsmValueBalance`. ([#12325](https://github.com/ZcashFoundation/zebra/pull/12325))
- Added `metrics::describe()`, which describes every metric the crate records, with its unit and a one-line description, and `metrics::LABELS`, which lists the label keys of each labelled metric.
- Added the `rpc.getblocktemplate.build.duration_seconds` and `rpc.getblocktemplate.first_template.duration_seconds` histograms, and the `rpc.submitblock.outcomes.total` counter with an `outcome` label.

### Changed

- Decode large submitted blocks and block proposals in parallel, off the async executor.
- `submitblock` gives a solved block proposal the decoded transactions of the proposal that Zebra validated, instead of decoding them again.
- `HexData` decodes hex strings with a lookup table, which is faster for block data. Invalid strings get the same errors as before.
- Changed `getblocktemplate` transaction templates to count transparent sigops with the Rust counter in `zebra-script` instead of zcashd's C++ interpreter. The counts are the same.
- The block template updater builds a coinbase-only template on a block that is still being verified, from the early mining work that the state publishes for that block, and `getblocktemplate` serves that template as soon as the block is the best chain tip. The block template updater only precomputes templates once the read state answers `ReadRequest::MiningCandidateChanges`.
- The block template updater validates each template it publishes as a block proposal, one at a time. It validates a template once its parent block is the chain tip. It drops a validation after 30 seconds, or when a template is published on another block. A template that isn't validated is verified like any other block when a miner submits it.
- `submit_block` returns `SubmitBlockErrorResponse::Inconclusive` for a block that is not verified and committed within 30 seconds, instead of waiting until the block is committed or dropped. The block is still verified in the background.

## [20.0.0] - 2026-11-16

### Changed

- Body-dependent block RPC methods backed by primary state report incomplete stored blocks as errors, distinct from unknown blocks. Standalone secondary sync retains finalized-tip updates until the complete tip body is visible.
- Stop enabling unused dependency features.

### Fixed

- RPC requests without valid cookie credentials now get an HTTP 401 response with a `WWW-Authenticate` header and a JSON-RPC error body instead of an empty reply ([#9190](https://github.com/ZcashFoundation/zebra/issues/9190)).
- The build script no longer reruns, rebuilding `zebra-rpc` and the crates that depend on it, when an unrelated file in the crate changes or when a copy such as a Docker image layer rounds file modification times to whole seconds ([#11854](https://github.com/ZcashFoundation/zebra/pull/11854)).

## [19.0.0] - 2026-10-22

### Breaking Changes

- Updated `zcash_primitives` to 0.31.0, `zcash_address` to 0.14.0, `zcash_transparent` to 0.11.0, `zcash_protocol` to 0.11.0 and `zcash_keys` to 0.17.0, whose `address::Address` is returned by `MinerParams::addr` ([#11614](https://github.com/ZcashFoundation/zebra/pull/11614), [#11784](https://github.com/ZcashFoundation/zebra/pull/11784), [#11877](https://github.com/ZcashFoundation/zebra/pull/11877)).
- `RpcMetricsMiddleware::new` and `RpcTracingMiddleware::new` now require an `Arc<HashSet<&'static str>>` of registered RPC method names, collected from `RpcModule::method_names()`. Unregistered names use the `unknown` method label in request, duration and error metrics, and the `unknown` value in the `rpc.method` span field ([#11837](https://github.com/ZcashFoundation/zebra/pull/11837)).
- Added the `z_converttex` RPC method, which converts a transparent P2PKH address to a ZIP 320 TEX address. Adding a method to the `Rpc` trait is a breaking change for downstream implementers.

### Changed

- The JSON-RPC compatibility middleware that rewrites `InvalidParams` error codes to the `zcashd`-compatible `Misc` code now changes only the error code, preserving the original error's `data` field (previously dropped) instead of rebuilding the response by hand ([#9097](https://github.com/ZcashFoundation/zebra/issues/9097)).
- The JSON-RPC version compatibility middleware no longer copies the request body an extra time when building the rewritten request ([#10574](https://github.com/ZcashFoundation/zebra/issues/10574)).
- `getaddresstxids` and `getaddressutxos` return an `InvalidParameter` error when a query matches more than 100,000 results or `maxEntries` is above 100,000, and the address methods reject more than 10,000 addresses ([#10686](https://github.com/ZcashFoundation/zebra/issues/10686)).
- The indexer's non-finalized state subscription accepts up to 100 known chain tips, up from 10, following the new test-network fork limit ([#11133](https://github.com/ZcashFoundation/zebra/issues/11133)).
- Raised the MSRV to 1.89.

### Fixed

- `Zec` amounts parsed from JSON floats are rounded to the nearest zatoshi instead of being rejected when the float times `COIN` is not an integer. About one in six amounts Zebra itself serializes failed to parse back into `GetBlockchainInfoResponse`, `GetBlockSubsidyResponse` and `getrawmempool` objects. ([#11562](https://github.com/ZcashFoundation/zebra/pull/11562))
- RPC requests with an explicit `"id": null` are now answered. The JSON-RPC compatibility middleware used to drop the `id`, which turned the request into a notification whose response was discarded ([#11625](https://github.com/ZcashFoundation/zebra/pull/11625)).
- `getinfo`, `getnetworkinfo` and `getpeerinfo` read the address book on a blocking thread, so waiting on its lock no longer parks an async runtime worker and stalls other RPC requests ([#11702](https://github.com/ZcashFoundation/zebra/pull/11702)).
- Reject TEX addresses in `getaddressbalance`, `getaddressutxos` and `getaddresstxids`, and in the lightwalletd gRPC address methods that share their validation. They previously parsed successfully but could never match an index entry, so queries returned an empty result instead of an error.

## [18.0.0] - 2026-10-01

### Breaking Changes

- `getblocktemplate` removes `transactions` and `prevblock` from its advertised `mutable` list, retaining only `time`. Its required coinbase depends on the selected transactions and parent; miners must request a new template instead of changing those independently ([#11530](https://github.com/ZcashFoundation/zebra/pull/11530)).
- `getblocktemplate` requires synchronization on all Proof-of-Work networks. Only Mainnet additionally checks tip timestamps against the 125-minute freshness allowance; synchronized public and custom Testnets can restart mining after a long stall. Networks with Proof-of-Work disabled bypass both checks. ([#11529](https://github.com/ZcashFoundation/zebra/pull/11529))
- `client::Input::NonCoinbase` gains a `prevout` field and `client::TransactionObject::new` takes it as an additional parameter, for `getblock` verbosity 3. Code constructing these types literally must add it. ([#11472](https://github.com/ZcashFoundation/zebra/pull/11472))
- Updated `zcash_primitives` to 0.31.0-pre.0, `zcash_protocol` to 0.11.0-pre.0, `zcash_address` to 0.14.0-pre.0 and `zcash_transparent` to 0.11.0-pre.0 for NU7, along with `orchard` 0.16, `sapling-crypto` 0.9 and `zcash_script` 0.6, and `zcash_keys` to 0.17.0-pre.0, whose `address::Address` is returned by `MinerParams::addr` ([#11559](https://github.com/ZcashFoundation/zebra/pull/11559)).

### Added

- `TransactionTemplate::new_coinbase_with_parent_pools`, which builds a coinbase whose block subsidy depends on the parent block's NSM value balance ([#11454](https://github.com/ZcashFoundation/zebra/pull/11454)).
- The `getblock` RPC now supports verbosity 3, which adds a `prevout` object (with `generated`, `height`, `value`, and `scriptPubKey`) to each transparent input and a `fee` field to each non-coinbase transaction, matching Bitcoin Core ([#11472](https://github.com/ZcashFoundation/zebra/pull/11472)).

### Changed

- From NU7 activation, `getblocktemplate` coinbases claim only the miner share after withholding 60% of aggregate fees, rounded down. The coinbase `fee` metadata is the negative net miner share, excluding the NSM contribution. Non-coinbase transaction fees remain gross ([#11487](https://github.com/ZcashFoundation/zebra/pull/11487), [#11530](https://github.com/ZcashFoundation/zebra/pull/11530), [#11554](https://github.com/ZcashFoundation/zebra/pull/11554)).
- Mining templates and subsidy queries depend on the parent block's NSM value balance once NSM reissuance is active. Block proposals must build on the current tip at the next height ([#11530](https://github.com/ZcashFoundation/zebra/pull/11530)).
- Block-template transaction selection shares the NU7 budget of 330 across Orchard actions, Ironwood actions, Sapling inputs and outputs, and twice the JoinSplit count, with per-pool limits of 330 Orchard actions, 330 Ironwood actions, 300 Sapling inputs plus outputs, and zero Sprout JoinSplits. It reserves the coinbase shielded-action budget before selecting mempool transactions, including Sapling coinbases ([#11529](https://github.com/ZcashFoundation/zebra/pull/11529)).
- `getnetworksolps` selects the 17- or 102-block averaging window for nonpositive block counts using the effective height in the same state snapshot, including requests above the current tip ([#11529](https://github.com/ZcashFoundation/zebra/pull/11529)).
- `getnetworksolps` returns an RPC error instead of panicking when the estimated solution rate exceeds its supported integer range ([#11529](https://github.com/ZcashFoundation/zebra/pull/11529)).
- Block templates honor network-specific median-time rules and the local two-hour future limit. Cached and on-demand work reject timestamp ranges invalidated by clock rollback. Cached Testnet difficulty expires according to the candidate-height median-time rule. ([#11529](https://github.com/ZcashFoundation/zebra/pull/11529))
- `getblocktemplate` transaction dependency lists contain unique, 1-based indexes into the final selected transaction order instead of always being empty ([#11530](https://github.com/ZcashFoundation/zebra/pull/11530)).
- Discard late coinbase precomputations from an older height or parent-reserve context instead of letting them evict the cached coinbases for the current tip ([#11530](https://github.com/ZcashFoundation/zebra/pull/11530)).
- `getblocksubsidy` rejects heights above the consensus limit before reading state or computing subsidy. ([#11530](https://github.com/ZcashFoundation/zebra/pull/11530))
- Deserialize omitted funding-stream and lockbox-stream arrays as empty in `GetBlockSubsidyResponse`, matching the existing RPC wire format for Regtest and networks with no configured streams ([#11530](https://github.com/ZcashFoundation/zebra/pull/11530)).
- Malformed Orchard receivers in `z_list_unified_receivers` now return `InvalidParameter`, matching Sapling receiver validation ([#11530](https://github.com/ZcashFoundation/zebra/pull/11530)).
- `getstandardfee` on Mainnet reports 5000 zatoshis per logical action until the next block is at height 3,590,000, and 1000 from then on, following the deployment schedule in [zcash/zips#1352](https://github.com/zcash/zips/pull/1352), so wallets switch to the lower fee together after nodes that drop it reach end of support. Test networks report 1000 at every height. The mempool still accepts 1000 zatoshis per logical action ([#11557](https://github.com/ZcashFoundation/zebra/pull/11557)).

## [17.0.0] - 2026-09-23

### Breaking Changes

- `zebra-chain`'s `Transaction` type is now a newtype over `zcash_primitives::transaction::Transaction`, and appears in this crate's public API ([#10461](https://github.com/ZcashFoundation/zebra/pull/10461)).
- `config::Config::max_response_body_size` now has type `u32` instead of `usize`. Convert existing `usize` values before assigning them ([#11259](https://github.com/ZcashFoundation/zebra/pull/11259)).
- `config::rpc::Config` gains a public `lightwalletd_listen_addr: Option<SocketAddr>` field. Code constructing the config literally must add it; the default `None` disables the lightwalletd gRPC server ([#10953](https://github.com/ZcashFoundation/zebra/pull/10953)).
- `getaddressutxos` now accepts optional `startHeight` and `maxEntries` fields and bounds the state query by them. The JSON-RPC had no such fields before and silently dropped them, so a client that already sends them now receives fewer entries than before for the same request. The `GetAddressUtxos` gRPC method already accepted both, but applied them to the finished reply after the node had read every UTXO held by the named addresses; it now passes them through, so a request naming one address with a large UTXO set no longer costs the same whether it asks for one entry or all of them ([#11239](https://github.com/ZcashFoundation/zebra/issues/11239)).
- Replaced `impl From<MetaAddr> for PeerInfo` with `PeerInfo::from_meta_addr(meta_addr, banscore)`. The `banscore` field of `getpeerinfo` now comes from the address book's per-peer-group ban state, so every address in an IPv6 `/64` reports the same score ([#11255](https://github.com/ZcashFoundation/zebra/issues/11255)).

### Added

- A new `lightwalletd` module with a tonic gRPC server that implements the lightwalletd `CompactTxStreamer` interface (`lightwalletd::server::init`), and a new `rpc.lightwalletd_listen_addr` config field to enable it ([#10953](https://github.com/ZcashFoundation/zebra/pull/10953)).
- Method `methods::RpcImpl::spawn_block_template_updater()`, which spawns a task that keeps a template precomputed for the current chain tip, and returns `None` when mining isn't configured ([#11370](https://github.com/ZcashFoundation/zebra/issues/11370)).

### Changed

- `getblocktemplate` builds the shielded coinbase with the Sapling prover shared with `zebra-consensus` instead of parsing the bundled Sapling parameters on every build, which removes a parameter parse from every coinbase construction, transparent miner addresses included ([#11337](https://github.com/ZcashFoundation/zebra/pull/11337)).
- When available, the `getblocktemplate` RPC answers from the template precomputed by `methods::RpcImpl::spawn_block_template_updater()`. A cached call validates the chain tip against the state instead of reading the mempool, selecting transactions, and building a coinbase transaction; without usable cached work, it builds a template on demand. Long polling waits for a different long poll ID, a chain tip change, or for `max_time` to pass. Tip freshness is checked again after waiting, and cached Testnet work is refreshed when minimum-difficulty rules make easier work available. Background coinbase proofs remain bounded across tip changes. A precomputed template's transactions can be a few seconds behind the mempool ([#11370](https://github.com/ZcashFoundation/zebra/issues/11370)).

### Fixed

- The `non_finalized_state_change` indexer subscription is no longer dropped when the listener buffer fills. A full buffer is ordinary backpressure during the initial send of the non-finalized state, so subscriptions were dropped on connect and clients reconnected in a loop, logging `slow consumer, dropping non_finalized_state_change stream after buffer filled`. `TrustedChainSync` also waits before re-subscribing after a stream ends or errors ([#11265](https://github.com/ZcashFoundation/zebra/issues/11265)).
- Long polling `getblocktemplate` requests no longer build a coinbase transaction each, which ran a shielded proof per request for a miner address with a shielded component. The next tip's coinbase is built once and shared, and a request for a shielded miner address waits longer for the precomputed template rather than falling back to a build of its own ([#10747](https://github.com/ZcashFoundation/zebra/issues/10747)).
- `z_gettreestate` no longer returns null commitments for a block it found when a concurrent reorg moves that block onto a side chain ([#10820](https://github.com/ZcashFoundation/zebra/pull/10820)).

## [16.0.0] - 2026-08-10

### Breaking Changes

- Requires `zebra-chain` 12.0.0, whose `Height` type is used by this crate's public API,
  including `RpcImpl::with_end_of_support_height`. The `Rpc` trait also has a new required
  `get_deprecation_info` method ([#11097](https://github.com/ZcashFoundation/zebra/pull/11097)).

### Added

- New `getdeprecationinfo` RPC method and `GetDeprecationInfoResponse` type. The reported end of
  support height is set with `RpcImpl::with_end_of_support_height`; without it the response omits
  the `end_of_service` object ([#11097](https://github.com/ZcashFoundation/zebra/pull/11097)).

### Changed

- The indexer gRPC server now bounds concurrent HTTP/2 streams per connection (20)
  and closes dead connections via HTTP/2 keepalive pings (30s interval, 10s timeout)
  ([#10980](https://github.com/ZcashFoundation/zebra/pull/10980)).

### Fixed

- `getblocksubsidy` now returns NU6-era funding stream metadata (recipient names and
  specification URLs) for NU6.1 and later upgrades. Amounts and addresses were never
  affected ([#11172](https://github.com/ZcashFoundation/zebra/pull/11172)).
- Clarified the error message returned by `getrawtransaction` for transactions
  that are not in the mempool or best chain
  ([#11014](https://github.com/ZcashFoundation/zebra/pull/11014)).
- Fixed coinbase cache eviction that rebuilt shielded proofs on every
  `getblocktemplate` poll when the mempool had fee-paying transactions
  ([#10954](https://github.com/ZcashFoundation/zebra/pull/10954)).

## [15.0.0] - 2026-07-27

### Breaking Changes

- Requires `zebra-network` 11.0.0, whose `address_book_peers::AddressBookPeers` trait bounds
  this crate's public API (`methods::RpcImpl`). Consumers that implement it must upgrade with
  this crate ([#11071](https://github.com/ZcashFoundation/zebra/pull/11071)).

### Changed

- Updated `zcash_primitives` and `zcash_proofs` to 0.30, `zcash_keys` to 0.16, and
  `zcash_transparent` to 0.10
  ([#11111](https://github.com/ZcashFoundation/zebra/pull/11111)).
- `zebra-chain` dependency bumped to `11.3.0`.
- `zebra-consensus` dependency bumped to `14.0.1`.
- `zebra-network` dependency bumped to `11.0.0`.
- `zebra-node-services` dependency bumped to `9.1.2`.
- `zebra-script` dependency bumped to `10.1.2`.
- `zebra-state` dependency bumped to `12.0.1`.

## [14.0.0] - 2026-07-24

### Breaking Changes

- `getblock` verbosity 2 now returns transaction objects for side-chain blocks with `height` set to `-1` and `confirmations` set to `0`, instead of panicking while serializing them ([#10606](https://github.com/ZcashFoundation/zebra/pull/10606)).

### Changed

- Requires `zebra-consensus` 14.0.0 and `zebra-state` 12.0.0, whose types appear in this
  crate's public API (`methods::RpcImpl`, `indexer::server::IndexerRPC`).
- `zebra-network` dependency bumped to `10.2.1`.

### Fixed

- `getblock`, `getblockheader`, and `gettxout` now bind follow-up state queries to the block hash or chain tip resolved by the first read, so responses do not combine state from different best chains during a reorg or tip advance ([#10606](https://github.com/ZcashFoundation/zebra/pull/10606)).

## [13.0.0] - 2026-07-22

### Changed

- Requires `zebra-consensus` 13.0.0. `zebra-consensus`'s `error::TransactionError` appears in this
  crate's public API (`TransactionTemplate::new_coinbase`), so its new variants are a breaking
  change here too.
- `zebra-state` dependency bumped to `11.1.1`.

## [12.1.0] - 2026-07-17

### Added

- `methods::RpcServer::generate_to_address`, the regtest-only
  `generatetoaddress` RPC handler that mines a requested number of blocks paying
  coinbase to a caller-supplied address
  ([#10952](https://github.com/ZcashFoundation/zebra/pull/10952)).
- `GetBlockTemplateHandler::set_miner_params`, which overrides the miner
  parameters used to build coinbase transactions on a cloned handler, so
  `generatetoaddress` can mine to a caller-specified address without changing the
  configured default
  ([#10952](https://github.com/ZcashFoundation/zebra/pull/10952)).

## [12.0.0] - 2026-07-17

### Added

- `methods::RpcServer::get_standard_fee`, the `getstandardfee` RPC returning the ZIP-317
  marginal fee ([#10717](https://github.com/ZcashFoundation/zebra/pull/10717)).

### Changed

- Requires `zebra-state` 11.0.0 and `zebra-consensus` 12.0.0, whose types appear in this
  crate's public API (`methods::RpcImpl`, `indexer::server::IndexerRPC`).
- `zebra-chain` dependency bumped to `11.2.0`.
- `zebra-network` dependency bumped to `10.1.1`.
- `zebra-node-services` dependency bumped to `9.1.1`.
- `zebra-script` dependency bumped to `10.1.1`.

### Fixed

- Block template transaction selection now reserves space for the block header and the
  transaction count, so assembled blocks can no longer exceed the consensus size limit
  (GHSA-95m2-vx53-v2jw).

## [11.1.0] - 2026-07-10

### Changed

- MSRV is now 1.88

### Fixed

- A read-state syncer startup hang where a co-located consumer whose finalized state
  had caught up past the node's non-finalized root would re-subscribe endlessly instead
  of syncing ([#10841](https://github.com/ZcashFoundation/zebra/pull/10841))

## [11.0.0] - 2026-07-02

### Added

- `client::GetBlockchainInfoBalance::ironwood`, exposing the Ironwood value pool
  in `getblockchaininfo`.
- `client::TransactionObject::ironwood`, exposing a v6 transaction's Ironwood bundle
  in verbose `getrawtransaction`/`getblock` output.
- `client::GetTreestateResponse::ironwood`, exposing the Ironwood treestate in
  `z_gettreestate` from NU6.3 activation.
- `methods::IronwoodTrees`
- `methods::GetBlockTrees::ironwood`, exposing the Ironwood note commitment tree size
  in verbose `getblock` output. The `ironwood` pool is also served by
  `z_getsubtreesbyindex`.
- The indexer gRPC service has a new unary `GetBlock` method that returns a block
  from the best chain by hash or height (`indexer::BlockRequest`,
  `indexer::indexer_server::Indexer::get_block`,
  `indexer::indexer_client::IndexerClient::get_block`).
- The indexer `NonFinalizedStateChange` subscription accepts the caller's known chain
  tip hashes and streams only the blocks above them, so a re-subscribing consumer
  resumes instead of being sent the entire non-finalized state again. The method now
  takes the new `indexer::NonFinalizedStateChangeRequest` message (was `Empty`).
- `config::mining::ExtraCoinbaseData` and `config::mining::ExtraCoinbaseDataTooLong`.

### Changed

- Migrated to `zcash_primitives 0.29.0-pre.0` (and the rest of the librustzcash NU6.3
  pre-release wave: `orchard 0.15.0-pre.1`, `zcash_address 0.13.0-pre.0`,
  `zcash_keys 0.15.0-pre.0`, `zcash_proofs 0.29.0-pre.0`, `zcash_protocol 0.10.0-pre.0`,
  `zcash_transparent 0.9.0-pre.0`).
- `methods::BlockchainValuePoolBalances` is now `[GetBlockchainInfoBalance; 6]`
  (was `; 5`), and `GetBlockchainInfoBalance::{value_pools, zero_pools}` were
  updated for the added Ironwood pool.
- `client::TransactionObject::confirmations` is now `Option<i64>` (was `Option<u32>`), so
  side-chain blocks report negative confirmations instead of panicking; the
  `confirmations` parameter of `client::TransactionObject::{new, from_transaction}` changed
  accordingly
  ([GHSA-x6v8-c2xp-928m](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-x6v8-c2xp-928m)).
- The following constructors take the new Ironwood fields as additional parameters:
  - `client::GetTreestateResponse::new` (`ironwood: Option<Treestate>`)
  - `client::TransactionObject::new` (`ironwood: Option<Orchard>`)
  - `methods::GetBlockTrees::new` (`ironwood: u64`)
- Zebra now prepends a `🦓` marker to the coinbase input of every block it builds.
- `config::mining::Config::extra_coinbase_data` is now `Option<ExtraCoinbaseData>` (was
  `Option<String>`), limited to 86 bytes (was 94) and validated on construction.
- The read-state syncer (`TrustedChainSync`) applies backpressure to the non-finalized
  block stream instead of dropping blocks for a slow consumer, bridges the gap between
  a lagging finalized tip and the streamed non-finalized chain by fetching the missing
  finalized blocks via `GetBlock`, and bounds its indexer streams with read timeouts
  and HTTP/2 keep-alive so a half-open connection re-subscribes instead of hanging.

### Fixed

- `getblocktemplate` now caches the built coinbase transaction per `(height, fees)`, so repeated
  short-poll requests within a block no longer rebuild it. This avoids re-running the
  Sapling/Orchard proof on every request when mining to a shielded address, which otherwise pegged
  the CPU and made each template take seconds.
- `TrustedChainSync` no longer busy-loops and saturates logs when a block repeatedly
  fails to commit to the non-finalized state: it now backs off before re-subscribing
  and only logs the warning on transitions.
  ([#10741](https://github.com/ZcashFoundation/zebra/pull/10741))
- `TrustedChainSync` no longer races the finalized-tip catch-up task while its secondary
  database lags the primary, which failed commits as duplicates and caused per-second
  re-subscribe churn.
  ([#10818](https://github.com/ZcashFoundation/zebra/pull/10818))

## [10.0.1] - 2026-06-18

### Changed

- `zebra-state` dependency bumped to `9.0.1`, and `zebra-consensus` to `9.0.1`

## [10.0.0] - 2026-06-10

### Breaking Changes

- Changed `client::PeerInfo::new()` to take additional `services`, `lastrecv`,
  `banscore`, `subver`, `version`, and `connection_state` parameters.

### Added

- `getpeerinfo` RPC response now includes `services`, `lastrecv`, `banscore`,
  `subver`, `version`, and `connection_state` fields
  ([#10443](https://github.com/ZcashFoundation/zebra/pull/10443)).
- `client::PeerInfo::services()`, `lastrecv()`, `banscore()`, `subver()`,
  `version()`, and `connection_state()` accessors.

### Fixed

- `getrawmempool(true)`: avoid rebuilding the mempool address index per
  transaction, improving performance for large mempools
  ([#10599](https://github.com/ZcashFoundation/zebra/pull/10599)).

## [9.0.0] - 2026-06-02

### Changed

- `getblocktemplate` block proposals now support the NU6.2 network upgrade.

## [8.0.0] - 2026-05-28

This release fixes two RPC security issues:

- Reject non-ASCII `longpollid` values in the `getblocktemplate` RPC before
  fixed-field slicing
  ([GHSA-qv2r-v3mx-f4pf](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-qv2r-v3mx-f4pf)).
- Return an `InvalidParameter` error for malformed Sapling receivers in the
  `z_listunifiedreceivers` RPC instead of panicking
  ([GHSA-c8w6-x74f-vmg3](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-c8w6-x74f-vmg3)).

### Removed

- `client::TransactionTemplate::from_coinbase()`; replaced by `new_coinbase()`
- `server::http_request_compatibility::With` trait and its impls on `HttpRequestMiddleware`
- `fetch_state_tip_and_local_time()`; replaced by `fetch_chain_info()`
- `generate_coinbase_and_roots()`; replaced by `TransactionTemplate::new_coinbase()` and `DefaultRoots::from_coinbase()`
- `calculate_miner_fee()`, `standard_coinbase_outputs()`, `fake_coinbase_transaction()`
- `GetBlockTemplateHandler::{miner_address, extra_coinbase_data, set_extra_coinbase_data}()`

### Changed

- `client::DefaultRoots::from_coinbase()` return type changed from `Result<Self, Box<dyn Error>>` to `Self`
- `client::TransactionTemplate::new_coinbase()` parameter changed from `mempool_txs` to `txs_fee: Amount<NonNegative>`
- `BlockTemplateResponse::new_internal` signature reworked: now takes
  `(net, precomputed_coinbase: Option<TransactionTemplate<NegativeOrZero>>, miner_params: &MinerParams, chain_info: &GetBlockTemplateChainInfo, long_poll_id, mempool_txs, submit_old, [zip233_amount])`.
- `validate_block_proposal` now takes `&Network` instead of `Network`.
- `select_mempool_transactions` signature reworked: now takes
  `(net, height, miner_params: &MinerParams, mempool_txs, mempool_tx_deps, [zip233_amount])`;
  the `extra_coinbase_data` argument has been removed.
- `GetBlockTemplateHandler::new` no longer panics on an invalid miner address;
  it stores `Option<MinerParams>` and the request handler returns an error if
  miner parameters are missing.
- `long_poll::LongPollId::from_str` now requires ASCII input
  ([GHSA-qv2r-v3mx-f4pf](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-qv2r-v3mx-f4pf)).
- `zebra-chain` dependency bumped to `8.0.0`.
- `zebra-consensus` dependency bumped to `7.0.0`.
- `zebra-network` dependency bumped to `7.0.0`.
- `zebra-node-services` dependency bumped to `6.0.0`.
- `zebra-script` dependency bumped to `7.0.0`.
- `zebra-state` dependency bumped to `7.0.0`.

### Added

- `client`:
  - `DefaultRoots::from_coinbase()`
  - `TransactionTemplate::new_coinbase(net, height, miner_params, txs_fee, [zip233_amount])`
- `MinerParams` struct and `MinerParamsError` enum
  (`MissingAddr`, `InvalidAddr`, `OversizedData`, `InvalidMemo`):
  - `addr()`, `data()`, `memo()`, `new()`
  - `randomize_memo()`, `randomize_data()`
  - `impl From<zcash_keys::address::Address>`
- `config::mining`:
  - `MinerAddressType` enum (`Transparent`, `Sapling`, `Unified`)
  - `MinerAddressTypeIter` struct (strum-derived iterator for `MinerAddressType`)
  - `Config::miner_memo` field
  - `default_miner_address()` function
- `methods::types::get_block_template::constants::MAX_MINER_DATA_LEN`.
- `GetBlockTemplateHandler::randomize_coinbase_data(&mut self)` and
  `GetBlockTemplateHandler::miner_params(&self) -> Option<&MinerParams>`.
- `fetch_chain_info()`; replacement for removed `fetch_state_tip_and_local_time()`.

### Fixed

- `getblocktemplate` now precomputes a coinbase transaction for `tip_height + 2`
  and, on a chain-tip change, immediately returns an empty-block template using
  that precomputed coinbase
  ([#10170](https://github.com/ZcashFoundation/zebra/pull/10170)).

## [7.0.0] - 2026-05-01

This release fixes four RPC security issues:

- [GHSA-jg86-rwhm-fhg4](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-jg86-rwhm-fhg4): cookie file is now written with explicit `0600` permissions on Unix; symlinks at the cookie path are rejected.
- [GHSA-8r29-5wjm-jgvx](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-8r29-5wjm-jgvx): HTTP request bodies are bounded before allocation, with the limit derived from `MAX_BLOCK_BYTES` to accommodate `submitblock`.
- [GHSA-826r-gfq8-x79q](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-826r-gfq8-x79q): gRPC indexer streams use `try_send` to drop slow subscribers instead of backpressuring the server; the buffer was reduced from 4000 to 64.
- [GHSA-w23c-6rpp-ff87](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-w23c-6rpp-ff87): `getrawtransaction` reuses the caller-provided block hash and best-chain flag from the initial query, fixing a TOCTOU race against a third state lookup.

### Added

- `methods::BlockObject::n_tx(&self) -> usize`, exposing the per-block
  transaction count in the verbose `getblock` response.

### Changed

- Migrated to `zcash_primitives 0.27` (and the rest of the librustzcash 2026-04
  release wave), which replaces the yanked `core2` dependency with `corez`.
- `methods::BlockObject::new` gained a required `n_tx: usize` parameter,
  inserted positionally between `final_orchard_root` and `tx`.
- `server::http_request_compatibility`:
  - `HttpRequestMiddleware::new` gained a required
    `max_request_body_size: usize` parameter.
  - `HttpRequestMiddlewareLayer::new` gained a required
    `max_request_body_size: usize` parameter.
  Both bound HTTP request bodies before allocation; see
  [GHSA-8r29-5wjm-jgvx](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-8r29-5wjm-jgvx).

## [6.0.2] - 2026-04-17

### Fixed

- Fixed a [panic that could be triggered in the RPC interface on HTTP
  errors](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-29x4-r6jv-ff4w),
  such as resetting the connection halfway through a request. We do not consider
  this a critical issue since the RPC port is security-sensitive and should not
  be opened publicly, but we plan to update our documentation to make this
  clear.

## [6.0.1] - 2026-03-26

### Fixed

- Fixed the computation of miner rewards in `getblocksubsidy` RPC

## [6.0.0] - 2026-03-12

### Breaking Changes

- `zebra-chain` bumped to `6.0.0`
- `zebra-script` bumped to `5.0.0`
- `zebra-state` bumped to `5.0.0`
- `zebra-node-services` bumped to `4.0.0`
- `zebra-consensus` bumped to `5.0.0`
- `zebra-network` bumped to `5.0.0`

### Removed

- Python QA RPC test framework folder.

### Added

- Added `get_tx_out` method and `OutputObject` response.
- OpenRPC support (#10201):
  - `openrpsee` dependency
  - Added `build_rpc_schema()` to generate a map of the node's supported RPC interface at build time
  - Use the generated OpenRPC schema to serve the `rpc.discover` RPC method.

### Changed

- `GetBlockTemplateRequestMode`, `GetBlockTemplateCapability`, `GetBlockTemplateParameters`, `LongPollId`,
  `SubmitBlockParameters`, `GetAddressBalanceRequest`, `DGetAddressBalanceRequest`, `GetAddressUtxosRequest`,
  `DGetAddressUtxosRequest`, `DGetAddressTxIdsRequest` and `AddNodeCommand` now derives `schemars::JsonSchema`

## [5.0.0] - 2026-02-05

### Breaking Changes

- `zebra-chain` bumped to `5.0.0`
- `zebra-script` bumped to `4.0.0`
- `zebra-state` bumped to `4.0.0`
- `zebra-node-services` bumped to `3.0.0`
- `zebra-consensus` bumped to `4.0.0`
- `zebra-network` bumped to `4.0.0`

### Added

- `server/rpc_metrics` module.
- `server/rpc_tracing` module.
- Dependency on the `metrics` crate.

## [4.0.0] - 2026-01-21 - Yanked

Most changes are related to a fix to `getinfo` RPC response which used a string
for the `errors_timestamp` field, which was changed to `i64` to match `zcashd`.

### Breaking Changes

- Changed `FixRpcResponseMiddleware` from non-generic to generic struct `FixRpcResponseMiddleware<S>`
- Changed `GetInfoResponse::errors_timestamp()` return type from `&String` to `i64`
- Changed `GetInfoResponse::from_parts()` parameter `errors_timestamp` from `String` to `i64`
- Changed `GetInfoResponse::into_parts()` return type for `errors_timestamp` from `String` to `i64`
- Changed `GetInfoResponse::new()` parameter `errors_timestamp` from `String` to `i64`
- Changed `PeerInfo::new()` to require `pingtime: Option<f64>` and `pingwait: Option<f64>` parameters
- Added `Config::max_response_body_size` field of type `usize`

### Added

- Added `PeerInfo::pingtime()` method returning `&Option<f64>`
- Added `PeerInfo::pingwait()` method returning `&Option<f64>`
- Added `RpcImpl::ping()` async method
- Added `RpcServer::ping()` async trait method
- Added `zebra_rpc::server::rpc_tracing` module
- Added `RpcTracingMiddleware<S>` with `new()`, `call()`, and `RpcServiceT` implementation

## [3.1.0] - 2025-11-17

## Added

- Populated `asm` field returned by Zebra's RPC methods with code in script outputs as well as script types ([#10019](https://github.com/ZcashFoundation/zebra/pull/10019))

### Fixed

- Republicized `valid_addresses` method ([#10021](https://github.com/ZcashFoundation/zebra/pull/10021))

## [3.0.0] - 2025-10-15

In this release we continue refining the RPC interface as part of the zcashd deprecation
process and third-party integration improvements.

### Breaking Changes

- Removed the `GetAddressBalanceRequest::valid_address_strings` method.
- Changed `GetTreestateResponse::new()` to take six parameters instead of five.
- Changed `Commitments::new()` to take the new `final_root` parameter.
- Changed `TransactionObject::new()` to take 26 parameters instead of 25.
- Changed `Orchard::new()` to take seven parameters instead of three.
- Marked `GetTreestateResponse::{from_parts, into_parts}` as deprecated.
- The `RpcServer` trait is no longer sealed, allowing external implementations.

### Changed

- Allow `zebra-rpc` to be compiled without `protoc` ([#9819](https://github.com/ZcashFoundation/zebra/pull/9819))

### Added

- `getmempoolinfo` RPC method ([#9870](https://github.com/ZcashFoundation/zebra/pull/9870))
- `getnetworkinfo` RPC method ([#9887](https://github.com/ZcashFoundation/zebra/pull/9887))
- Support for the `chainInfo` field in `getaddressutxos` RPC method ([#9875](https://github.com/ZcashFoundation/zebra/pull/9875))
- Introduce `BytesInDisplayOrder` trait to standardize byte-reversed encoding in RPC ([#9810](https://github.com/ZcashFoundation/zebra/pull/9810))

### Fixed

- Use `STANDARD` Base64 for RPC auth encoding/decoding ([#9968](https://github.com/ZcashFoundation/zebra/pull/9968))
- Fixed issue around copying generated files to output directory when `protoc` or `.proto` files are unavailable ([#10006](https://github.com/ZcashFoundation/zebra/pull/10006))

## [2.0.1] - 2025-08-22

### Changed

- Removed dependency on `protoc`

## [2.0.0] - 2025-08-07

### Breaking Changes

- Changed the `deferred` value pool identifier to `lockbox` in `getblock` and
  `getblockchaininfo`.

### Changed

- Slice `[GetBlockchainInfoBalance; 5]` type is aliased as `BlockchainValuePoolBalances`

## [1.0.0] - 2025-07-11

First "stable" release. However, be advised that the API may still greatly
change so major version bumps can be common.
