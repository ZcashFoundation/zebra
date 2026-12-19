# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org).

## [11.1.3] - 2026-12-19

### Changed

- Updated the following local packages: zebra-rpc

## [11.1.2] - 2026-12-15

### Changed

- Updated the following local packages: zebra-node-services, zebra-chain, zebra-rpc

## [11.1.1] - 2026-12-11

### Changed

- Updated the following local packages: zebra-node-services, zebra-chain, zebra-rpc

## [11.1.0] - 2026-12-10

### Changed

- Raised the MSRV to 1.91.

## [11.0.2] - 2026-12-07

### Changed

- Updated the following local packages: zebra-node-services, zebra-chain, zebra-rpc

## [11.0.1] - 2026-12-01

### Changed

- Updated the following local packages: zebra-node-services, zebra-chain, zebra-rpc

## [11.0.0] - 2026-11-16

### Breaking Changes

- Remove the unused `zcash_primitives` Cargo feature and optional dependency; remove this feature from dependency declarations.

## [10.0.4] - 2026-10-22

### Changed

- Raised the MSRV to 1.89.

## [10.0.3] - 2026-10-01

### Changed

- Updated the following local packages: zebra-node-services, zebra-chain, zebra-rpc

## [10.0.2] - 2026-09-23

### Changed

- Updated the following local packages: zebra-node-services, zebra-chain, zebra-rpc

## [10.0.1] - 2026-08-10

### Changed

- Updated the following local packages: zebra-chain, zebra-rpc, zebra-node-services

## [10.0.0] - 2026-07-27

### Breaking Changes

- Requires `zebra-rpc` 15.0.0, which in turn requires `zebra-network` 11.0.0
  ([#11071](https://github.com/ZcashFoundation/zebra/pull/11071)).

### Changed

- Updated `zcash_primitives` to 0.30
  ([#11111](https://github.com/ZcashFoundation/zebra/pull/11111)).
- `zebra-chain` dependency bumped to `11.3.0`.
- `zebra-node-services` dependency bumped to `9.1.2`.
- `zebra-rpc` dependency bumped to `15.0.0`.

## [9.1.4] - 2026-07-24

### Changed

- `zebrad-log-filter` no longer requires GNU sed, and no longer reads the `GNU_SED`
  environment variable. Backslashes in log lines are now printed as-is
  ([#11050](https://github.com/ZcashFoundation/zebra/pull/11050))
- `zebra-rpc` dependency bumped to `14.0.0`.

### Security

- `zebrad-log-filter` no longer runs log text as a shell command. Previously a log line
  containing a single quote could execute arbitrary commands as the user running the filter
  ([#11050](https://github.com/ZcashFoundation/zebra/pull/11050))

## [9.1.3] - 2026-07-22

### Changed

- `zebra-rpc` dependency bumped to `13.0.0`.

## [9.1.2] - 2026-07-17

### Changed

- `zebra-rpc` dependency bumped to `12.1.0`.

## [9.1.1] - 2026-07-17

### Changed

- Dependencies bumped: `zebra-chain` to `11.2.0`, `zebra-rpc` to `12.0.0`, and
  `zebra-node-services` to `9.1.1`.

## [9.1.0] - 2026-07-10

### Changed

- MSRV is now 1.88

## [9.0.0] - 2026-07-02

### Changed

- `zebra-chain` dependency bumped to `11.0.0`, `zebra-rpc` to `11.0.0`, and
  `zebra-node-services` to `9.0.0`.
- Migrated to `zcash_primitives 0.29.0-pre.0` and `zcash_protocol 0.10.0-pre.0`.
- Replaced the unmaintained `structopt` dependency with `clap` for command-line parsing
  ([#10766](https://github.com/ZcashFoundation/zebra/pull/10766))

## [8.0.1] - 2026-06-18

### Changed

- `zebra-rpc` dependency bumped to `10.0.1`
- `zebra-checkpoints` now backs off `MAX_BLOCK_REORG_HEIGHT` (1000) instead of the coinbase
  maturity (100) when choosing the highest checkpoint.

## [8.0.0] - 2026-06-10

### Changed

- `zebra-chain` dependency bumped to `10.0.0`, `zebra-rpc` to `10.0.0`, and
  `zebra-node-services` to `8.0.0`. No other changes to this crate.

## [7.0.0] - 2026-06-02

### Changed

- Update to `zebra-chain` 9.0.0, `zebra-rpc` 9.0.0, and `zebra-node-services` 7.0.0
  (NU6.2 support). No other changes to this crate.

## [6.0.0] - 2026-05-01

### Changed

- `zebra-chain` bumped to `7.0.0`.
- `zebra-rpc` bumped to `7.0.0`.
- `zebra-node-services` bumped to `5.0.0`.

## [5.0.0] - 2026-03-12

### Breaking Changes

- `zebra-chain` was bumped to 6.0.0
- `zebra-rpc` was bumped to 6.0.0
- `zebra-node-services` bumped to 4.0.0

### Removed

- Removed Cargo features:
  - `serde`
  - `serde_yml`
  - `openapi-generator`
  - `quote`
  - `syn`
- The `openapi-generator` tool was removed in favor of OpenRPC.

## [4.0.0] - 2026-02-05

- `zebra-chain` was bumped to 5.0.0
- `zebra-rpc` was bumped to 5.0.0
- `zebra-node-services` bumped to 3.0.0

## [3.0.2] - 2026-01-21

This should have been a major release, see 4.0.0.

Dependencies updated.

## [3.0.1] - 2025-11-28

No API changes; internal dependencies updated.

## [3.0.0] - 2025-10-15

- Removed unused `jsonrpc` dependency.

## [2.0.0] - 2025-08-07

## Breaking Changes

- Removed unused `zcash_client_backend` dependency.

## [1.0.0] - 2025-07-11

First "stable" release. However, be advised that the API may still greatly
change so major version bumps can be common.
