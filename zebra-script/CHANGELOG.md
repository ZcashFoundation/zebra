# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org).

## [20.0.0] - 2026-12-15

### Breaking Changes

- Updated `zcash_primitives` to 0.32.0, whose `transaction::Transaction` implements `Sigops`.

## [19.0.0] - 2026-12-11

### Breaking Changes

- Updated `zcash_primitives` to 0.32.0-pre.1, whose `transaction::Transaction` implements `Sigops`.

## [18.0.0] - 2026-12-10

### Breaking Changes

- `CachedFfiTransaction::new` takes the outpoints and post-quantum (PQ) coins that the PQ inputs of the transaction spend, because the signature hash of every V7 input commits to them, and `CachedFfiTransaction::context_digest` commits to them too. The new `CachedFfiTransaction::new_legacy` takes no PQ coins, and returns the new `Error::PqCoinsMissing` for a transaction with a PQ input.
- Added `CachedFfiTransaction::is_valid_pq`, which verifies a post-quantum (PQ) input ([ZIP 248](https://zips.z.cash/zip-0248)): its body must match the commitment of the spent coin, and the body runs under the PQ script rules of `zcash_script`, with Bonsai signatures checked by `zpq-blake2-160`. Added `CachedFfiTransaction::pq_context_digest`, `pq_input_sigop_count`, `pq_sigop_count`, which takes the outpoint and coin that each PQ input spends and counts nothing for a coinbase transaction or for coins that aren't paired with its PQ inputs in order, and the errors `Error::Pq`, `Error::PqCommitmentMismatch` and `Error::PqLockUndefined`. `CachedFfiTransaction::p2sh_sigops` counts the signature checks of PQ inputs.
- Updated `zcash_script` to 0.7.0-pre.0, whose `pq::Error` appears in `Error::Pq`, and `zcash_primitives` to 0.32.0-pre.0, whose `transaction::Transaction` implements `Sigops`.

### Added

- Added the verification of the transparent inputs of V7 transactions ([ZIP 248](https://zips.z.cash/zip-0248)) to `CachedFfiTransaction::is_valid`: signatures are checked against the ZIP 248 sighash, and an input whose scripts give a signature check a signature that is not `SIGHASH_ALL` is invalid with the new `Error::SighashTypeNotAll`, even if its scripts succeed.
- Added `authenticate_pq_input`, which checks that the script of a post-quantum (PQ) input reveals the body that its coin commits to, without checking signatures, fails with the error of `CachedFfiTransaction::is_valid_pq`, and returns the input's signature checks.

### Changed

- `CachedFfiTransaction::new` returns an error for a V5 or later transaction with transparent inputs when the number of previous outputs differs from the number of inputs, instead of a transaction whose `is_valid` returns `Error::TxIndex`.
- Raised the MSRV to 1.91.

## [17.0.0] - 2026-12-07

### Changed

- Updated the following local packages: zebra-chain

## [16.0.0] - 2026-12-01

### Breaking Changes

- Replaced the C++ `libzcash_script` interpreter with the Rust `zcash_script` interpreter. `Error::Unknown` is replaced by `Error::Interpreter`, `Sigops::sigops` now returns `u32`, the `comparison-interpreter` feature is removed, and the new `legacy_sigop_count` counts sigops like zcashd's `GetSigOpCount(false)`.

### Added

- Added `CachedFfiTransaction::context_digest()`, a commitment to the transaction, consensus branch and spent outputs that `is_valid()` reads, so callers can remember successful script verifications. `CachedFfiTransaction::new()` computes it by hashing the spent outputs once, except for transactions none of whose inputs can pass `is_valid()` ([#11939](https://github.com/ZcashFoundation/zebra/pull/11939)).

## [15.0.0] - 2026-11-16

### Changed

- Updated the following local packages: zebra-chain

## [14.0.0] - 2026-10-22

### Breaking Changes

- Updated `zcash_primitives` to 0.31.0 and `zcash_transparent` to 0.11.0. `Sigops` is implemented for `zcash_primitives::transaction::Transaction`, so its users must upgrade `zcash_primitives` in lockstep ([#11614](https://github.com/ZcashFoundation/zebra/pull/11614), [#11784](https://github.com/ZcashFoundation/zebra/pull/11784), [#11877](https://github.com/ZcashFoundation/zebra/pull/11877)).
- Updated to the new major version of `zebra-chain`, whose types appear in the public API.

### Changed

- Raised the MSRV to 1.89.

### Fixed

- The per-signature-check sighash callback in `CachedFfiTransaction::is_valid()` reads the transparent output count from the underlying `zcash_primitives` bundle instead of rebuilding the whole output vector on every `SIGHASH_SINGLE` check.

## [13.0.0] - 2026-10-01

### Breaking Changes

- Updated `libzcash_script` to 0.2 and `zcash_script` to 0.6, whose `libzcash_script::Error` appears in `Error::Unknown` and `Sigops::sigops`, along with `zcash_primitives` 0.31.0-pre.0 and `zcash_transparent` 0.11.0-pre.0 for NU7 ([#11559](https://github.com/ZcashFoundation/zebra/pull/11559)).

## [12.0.0] - 2026-09-23

### Breaking Changes

- `zebra-chain`'s `Transaction` type is now a newtype over `zcash_primitives::transaction::Transaction`, and appears in this crate's public API ([#10461](https://github.com/ZcashFoundation/zebra/pull/10461)).
- `Sigops::scripts` returns `Vec<Vec<u8>>` instead of an iterator. Transaction inputs and outputs are rebuilt from `zcash_primitives` on each call, so the scripts cannot borrow from the transaction ([#10461](https://github.com/ZcashFoundation/zebra/pull/10461)).
- Removed `CachedFfiTransaction::inputs()`. It is no longer needed inside Zebra, and with `Transaction` now wrapping `zcash_primitives` it could only return a copy of the inputs, which caused quadratic memory consumption when every input is verified concurrently ([#11353](https://github.com/ZcashFoundation/zebra/pull/11353)). Eventually it might be replaced by a method that returns a reference to the original `zcash_transparent` inputs ([#10461](https://github.com/ZcashFoundation/zebra/pull/10461)).

## [11.0.0] - 2026-08-10

### Breaking Changes

- Requires `zebra-chain` 12.0.0, whose transaction, transparent output, network upgrade, and error
  types appear in this crate's public API.

### Changed

- Updated the following local packages: zebra-chain

## [10.1.2] - 2026-07-27

### Changed

- Updated `zcash_primitives` to 0.30. No other changes to this crate
  ([#11111](https://github.com/ZcashFoundation/zebra/pull/11111)).
- `zebra-chain` dependency bumped to `11.3.0`.

## [10.1.1] - 2026-07-17

### Changed

- `zebra-chain` dependency bumped to `11.2.0`.

## [10.1.0] - 2026-07-10

### Added

- The per-input P2SH sigop counter `p2sh_input_sigop_count` is now public, so callers
  can apply per-input standardness limits (zcashd's `MAX_P2SH_SIGOPS`) in addition to
  the existing transaction-wide `p2sh_sigop_count` total.

### Changed

- MSRV is now 1.88

## [10.0.0] - 2026-07-02

### Changed

- `zebra-chain` dependency bumped to `11.0.0`.
- Migrated to `zcash_primitives 0.29.0-pre.0`. No other changes to this crate.

## [9.0.0] - 2026-06-10

### Changed

- `zebra-chain` dependency bumped to `10.0.0`. No other changes to this crate.

## [8.0.0] - 2026-06-02

### Changed

- Update to `zebra-chain` 9.0.0 (NU6.2 support). No other changes to this crate.

## [7.0.1] - 2026-05-29

This release fixes one consensus security issue:

- The last P2SH input sigop count fix was incorrect. Properly fixed it to match zcashd
  ([GHSA-2prc-cj5x-4443](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-2prc-cj5x-4443)).

The impact of the issue for crate users will depend on the particular usage;
if you use it as a building block for a consensus node, you should update.

## [7.0.0] - 2026-05-28

This release fixes one consensus security issue:

- Route P2SH input sigop counts through the C++ FFI (`legacy_sigop_count_script`)
  instead of the pure-Rust `script::Code::sig_op_count` so the result matches
  `zcashd`'s `CScript::GetSigOpCount(true)` exactly. Prevents a consensus split
  on attacker-chosen redeem scripts
  ([GHSA-gf9r-m956-97qx](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-gf9r-m956-97qx)).

The impact of the issue for crate users will depend on the particular usage;
if you use it as a building block for a consensus node, you should update.

### Changed

- `zebra-chain` dependency bumped to `8.0.0`. No direct public-API changes in
  this crate beyond the consensus fix above, but consumers inherit
  `zebra-chain`'s breaking changes (notably `transparent::Input::Coinbase.data`
  changing from `CoinbaseData` to `Vec<u8>`).

## [6.0.1] - 2026-05-04

This release fixes one security issue:

- Reject V5 transparent inputs signed with `SIGHASH_SINGLE` (or
  `SIGHASH_SINGLE|ANYONECANPAY`) when the input has no transparent output at the
  same index
  ([GHSA-pvmv-cwg8-v6c8](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-pvmv-cwg8-v6c8)).
  Follow-up to
  [GHSA-cwfq-rfcr-8hmp](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-cwfq-rfcr-8hmp).

The impact of the issue for crate users will depend on the particular usage;
if you use it as a building block for a consensus node, you should update.

No public-API changes; internal-only fix.

## [6.0.0] - 2026-05-01

This release fixes an important security issue:

- [CVE-2026-XXXXX: Consensus Divergence in Transparent Sighash Hash-Type
  Handling due to Stale
  Buffer](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-gq4h-3grw-2rhv)

The impact of the issue for crate users will depend on the particular usage;
if you use it as a building block for a consensus node, you should update.

### Added

- `CachedFfiTransaction::p2sh_sigops(&self) -> u32`.
- `p2sh_sigop_count(tx, spent_outputs) -> u32`.

### Changed

- Migrated to `zcash_primitives 0.27` (and the rest of the librustzcash 2026-04
  release wave), which replaces the yanked `core2` dependency with `corez`.
- `Sigops::scripts` now returns `impl Iterator<Item = Vec<u8>>` instead of
  `impl Iterator<Item = &[u8]>`. The change ripples through every `Sigops`
  implementation:
  - `impl Sigops for zebra_chain::transaction::Transaction`
  - `impl Sigops for zebra_chain::transaction::UnminedTx`
  - `impl Sigops for CachedFfiTransaction`
  - `impl Sigops for zcash_primitives::transaction::Transaction`

## [5.0.1] - 2026-04-17

This release fixes an important security issue:

- [CVE-2026-XXXXX: Consensus Divergence in Transparent Sighash Hash-Type Handling](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-8m29-fpq5-89jj)

The impact of the issue for crate users will depend on the particular usage;
if you use it as a building block for a consensus node, you should update.

## [5.0.0] - 2026-03-12

- `zebra-chain` was bumped to `6.0.0`

## [4.0.0] - 2026-02-04

- `zebra-chain` was bumped to 5.0.0, requiring a major release

## [3.0.2] - 2026-01-21 - Yanked

This should have been a major release, see 4.0.0.

Dependencies updated.

## [3.0.1] - 2025-11-28

No API changes; internal dependencies updated.

## [3.0.0] - 2025-10-15

### Breaking changes

- Updated to the last version of `zcash_script` ([#9927](https://github.com/ZcashFoundation/zebra/pull/9927))

## [2.0.0] - 2025-08-07

### Breaking Changes

- Removed `legacy_sigop_count`; use the `Sigops` trait instead.

## [1.0.0] - 2025-07-11

First "stable" release. However, be advised that the API may still greatly
change so major version bumps can be common.
