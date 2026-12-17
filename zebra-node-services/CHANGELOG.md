# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org).

## [19.0.0] - 2026-12-15

### Breaking Changes

- Changed mempool::Response::UnspentOutput to carry transparent::CreatedOutput instead of transparent::Output.

## [18.0.0] - 2026-12-11

### Changed

- Updated the following local packages: zebra-chain

## [17.0.0] - 2026-12-10

### Breaking Changes

- Updated to the new major version of `zebra-chain`, whose types appear in the public API.

### Changed

- Raised the MSRV to 1.91.

## [16.0.0] - 2026-12-07

### Changed

- Updated the following local packages: zebra-chain

## [15.0.0] - 2026-12-01

### Breaking Changes

- `mempool::Request` and `mempool::Response` are not `#[non_exhaustive]`, so exhaustive matches on them must handle the new `VerifiedTransactionsForBlock` variants.

### Added

- Added `mempool::Request::VerifiedTransactionsForBlock`, which asks the mempool for its verified transactions with a block's mined hashes when the block's parent is its last seen tip, and `mempool::Response::VerifiedTransactionsForBlock`, which returns them by mined hash. The block verifier in `zebra-consensus` reuses their verification, so a mempool service must answer only with the output of the mempool transaction verifier, unmodified apart from the `time` and `height` that the mempool sets, with the tip height that each transaction was verified at as `height`, or with no transactions.

## [14.0.0] - 2026-11-16

### Breaking Changes

- Remove the unused `color-eyre` Cargo feature and optional dependency; remove this feature from dependency declarations.

## [13.0.0] - 2026-10-22

### Breaking Changes

- Updated to the new major version of `zebra-chain`. `constants` is re-exported from it, and the mempool `Request` and `Response` types carry its types.

### Changed

- The `rpc-client` `RpcRequestClient` now issues a distinct id per request and, in `json_result_from_call`, rejects a response whose `jsonrpc` version is missing or whose `id` doesn't match the request, instead of accepting any well-formed response ([#10687](https://github.com/ZcashFoundation/zebra/issues/10687)).
- Raised the MSRV to 1.89.

## [12.0.0] - 2026-10-01

### Breaking Changes

- Updated to `zebra-chain` 14.0.0, whose types appear in the re-exported `constants` module and in the mempool request and response types, so dependents must upgrade `zebra-chain` as well.

## [11.0.0] - 2026-09-23

### Changed

- Updated the following local packages: zebra-chain

## [10.0.0] - 2026-08-10

### Breaking Changes

- Requires `zebra-chain` 12.0.0, whose transaction types and checkpoint constants appear in this
  crate's public API.

### Changed

- Updated the following local packages: zebra-chain

## [9.1.2] - 2026-07-27

### Changed

- `zebra-chain` dependency bumped to `11.3.0`.

## [9.1.1] - 2026-07-17

### Changed

- `zebra-chain` dependency bumped to `11.2.0`.

## [9.1.0] - 2026-07-10

### Added

- `RpcRequestClient::new_with_timeout()` for constructing a client with a custom
  request timeout ([#10468](https://github.com/ZcashFoundation/zebra/pull/10468)).

### Changed

- MSRV is now 1.88
- `RpcRequestClient::new()` now applies a default 180-second request timeout, so RPC
  calls fail instead of hanging when a server accepts the connection but never responds.

## [9.0.0] - 2026-07-02

### Breaking Changes

- `mempool::Request::QueueFromPeer` now carries `candidates: Vec<Gossip>` instead of
  `txids: HashSet<UnminedTxId>`, so directly pushed transactions (`Tx` messages) are
  attributed to the sending peer and routed through the same per-peer admission
  accounting as advertised transaction IDs
  ([GHSA-m9xx-8rcj-vmgp](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-m9xx-8rcj-vmgp)).

## [8.0.0] - 2026-06-10

### Changed

- `zebra-chain` dependency bumped to `10.0.0`. No other changes to this crate.

## [7.0.0] - 2026-06-02

### Changed

- Update to `zebra-chain` 9.0.0 (NU6.2 support). No other changes to this crate.

## [6.0.0] - 2026-05-28

### Added

- `mempool::Request::QueueFromPeer { txids: HashSet<UnminedTxId>, source: SocketAddr }`
  variant, used to attribute mempool advertisements to the announcing peer for
  per-peer queue caps
  ([GHSA-4fc2-h7jh-287c](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-4fc2-h7jh-287c)).

### Changed

- `zebra-chain` dependency bumped to `8.0.0`. Consumers of re-exported
  `zebra-chain` items inherit that crate's breaking changes.

## [5.0.0] - 2026-05-01

### Changed

- `zebra-chain` bumped to `7.0.0`. No direct public-API changes in this crate,
  but consumers of re-exported `zebra-chain` items (e.g. `constants` from
  `parameters::checkpoint`) inherit that crate's breaking changes.

## [4.0.0] - 2026-03-12

### Breaking Changes

- `zebra-chain` dependency bumped to `6.0.0`.

### Added

- Added `Request::UnspentOutput`, `Response::TransparentOutput` and `CreatedOrSpent` to the mempool service.

## [3.0.0] - 2026-02-05

### Breaking Changes

- `zebra-chain` dependency bumped to `5.0.0`.

## [2.1.2] - 2026-01-21 - Yanked

This should have been a major release, see 4.0.0.

Dependencies updated.

## [2.1.1] - 2025-11-28

No API changes; internal dependencies updated.

## [2.1.0] - 2025-11-17

### Added

- Added helper traits for types implementing tower services ([#10010](https://github.com/ZcashFoundation/zebra/pull/10010))

## [2.0.0] - 2025-10-15

Added support for `getmempoolinfo` RPC method ([#9870](https://github.com/ZcashFoundation/zebra/pull/9870)).

### Breaking Changes

- Added `Request::QueueStats` and `Response::QueueStats` variants.
- Removed `constants` module.

## [1.0.1] - 2025-08-07

### Changed

- Bumped `zebra-chain` to `2.0.0`.

## [1.0.0] - 2025-07-11

First "stable" release. However, be advised that the API may still greatly
change so major version bumps can be common.
