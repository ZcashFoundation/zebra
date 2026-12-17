# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org).

## [0.2.45] - 2026-12-10

### Changed

- Raised the MSRV to 1.91.

## [0.2.44] - 2026-11-16

### Changed

- Raised the MSRV to 1.89.

## [0.2.43] - 2026-07-17

### Added

- `Fallback::new_with_policy`, which selects fallback behavior using a `FallbackPolicy`.
- `FallbackPolicy` trait with an `OnError` implementation matching the default
  fall-back-on-error behavior.
- `Fallback` and `future::ResponseFuture` gained an optional fallback-policy type
  parameter that defaults to `OnError`, so existing `Fallback<S1, S2>` uses and
  `Fallback::new` are unchanged.

## [0.2.42] - 2026-07-10

### Changed

- MSRV is now 1.88

## [0.2.41] - 2025-07-11

First "stable" release. However, be advised that the API may still greatly
change so major version bumps can be common.
