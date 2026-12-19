# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org).

## [25.0.0] - 2026-12-19

### Changed

- Updated the following local packages: zebra-state

## [24.0.0] - 2026-12-15

### Breaking Changes

- Added the `FrozenShieldedPool` variant to `error::TransactionError`, which is not `#[non_exhaustive]`, so exhaustive matches on it need an arm for it. The transaction verifiers return it for a transaction with a component in a shielded pool that is frozen at its height, under the draft ZIP "Emergency Freeze of Shielded Pools". No release sets a freeze height yet.
- Added the `shielded_pool_freeze_heights` field to `Config`, which is not `#[non_exhaustive]`, so struct literals of it need the field or `..Default::default()`. It sets the heights from which the `sapling`, `orchard` and `ironwood` pools are frozen, under the draft ZIP "Emergency Freeze of Shielded Pools". Added `Config::shielded_pool_freezes`, which checks them against the heights built into the release, and `router::init` applies them.
- Added `error::TransactionError::NonStandardTransactionSize { size }` and `transaction::check::MAX_STANDARD_TX_SIZE` (320,000 bytes), which the mempool transaction verifier enforces after structural consensus checks and before state lookups or signature verification ([ZIP 273](https://zips.z.cash/zip-0273)), with a peer misbehavior score of 0. Exhaustive matches on `TransactionError` must handle the new variant.
- Removed TransactionError::PqInputNotInBestChain now that MempoolTxVerifier resolves unmined post-quantum outputs from the mempool.
- Updated `zcash_primitives` to 0.32.0 and `zcash_transparent` to 0.13.0, whose `builder::Error` types convert to `error::TransactionError`, and `zcash_protocol` to 0.12.0, whose types appear in `halo2::Item::new`.

### Added

- Added `with_shielded_pool_freezes` to `transaction::BlockTxVerifier` and `transaction::MempoolTxVerifier`, which sets the shielded pool freeze heights that they apply. By default they apply the freeze heights built into the release for their network.
- Allowed MempoolTxVerifier post-quantum transparent inputs to spend unmined post-quantum outputs via mempool::Request::AwaitOutput while rejecting cross-kind unmined spends.

### Changed

- Checked transaction version support and consensus branch IDs before state lookups and NU6.3 Orchard pool-closure rules in `MempoolTxVerifier`, and returned a misbehaviour score of 100 for internal double-spends, `MaximumExpiryHeight`, `BlockError::SummingMinerFees`, and unsupported transaction versions in blocks.
- `BlockTxVerifier` and `MempoolTxVerifier` no longer block Tokio async worker threads while scanning post-quantum (PQ) unlock scripts, hashing their revealed script bodies, counting signature operations, or preparing transaction sighashes, offloading that work onto the Rayon thread pool.

## [23.0.0] - 2026-12-11

### Breaking Changes

- Updated `zcash_primitives` to 0.32.0-pre.1 and `zcash_transparent` to 0.13.0-pre.1, whose `builder::Error` types convert to `error::TransactionError`, and `zcash_protocol` to 0.12.0-pre.1, whose types appear in `halo2::Item::new`.

## [22.0.0] - 2026-12-10

### Breaking Changes

- Updated `zcash_primitives` to 0.32.0-pre.0 and `zcash_transparent` to 0.13.0-pre.0, whose `builder::Error` types convert to `error::TransactionError`, and `orchard` to 0.17.0-pre.0 and `zcash_protocol` to 0.12.0-pre.0, whose types appear in `halo2::Item::new`.
- Added the `V7ConsensusRule`, `SpentValueDeltaMismatch` and `V7NsmAddsValue` variants to `error::TransactionError`, which is not `#[non_exhaustive]`, so exhaustive matches on it need arms for them.
- Added `transaction::check::sapling_value_balance_non_negative()` and `transaction::check::coinbase_sapling_outputs_empty()`, with the `TransactionError::NegativeSaplingValueBalance` and `TransactionError::CoinbaseHasSaplingOutputs` variants, for the draft [ZIP 219](https://zips.z.cash/zip-0219) rules that close the Sapling pool to new value from NU8.
- The block and mempool transaction verifiers accept V7 transactions with post-quantum (PQ) transparent inputs and outputs from NU8 ([ZIP 248](https://zips.z.cash/zip-0248)). They run one script check for each PQ input, and count its signature checks as sigops. A legacy input spends only a legacy coin and a PQ input only a PQ coin, with the errors `TransactionError::LegacyInputSpendsPqCoin` and `TransactionError::PqInputSpendsLegacyCoin`. The V7 transaction rules of `zcash_primitives` cover PQ inputs and outputs, and the transparent value pool delta must equal the value of the legacy and PQ coins spent, less the legacy and PQ outputs. The mempool takes the coin of a PQ input only from the best chain, with the error `TransactionError::PqInputNotInBestChain`, whose misbehavior score is 0. `script::Request` has a `kind` field, a `script::InputKind`.

### Added

- Added `transaction::check::transparent_delta_matches_spent_coins` for the [ZIP 248](https://zips.z.cash/zip-0248) rule that the transparent value pool delta of a V7 transaction is the total value of the coins its legacy and post-quantum inputs spend, minus the total value of its legacy and post-quantum outputs. Transactions of earlier versions always pass.
- Added `transaction::check::MAX_STANDARD_PQ_SCRIPTSIG_SIZE` (166,912 bytes) and `transaction::check::mempool_standard_pq_inputs`, which the mempool transaction verifier applies to post-quantum (PQ) inputs before it verifies any signature, and which returns their signature checks. A PQ input that does not reveal the body of its coin fails with `TransactionError::Script`, whose misbehavior score is 100, and a PQ input script above the limit fails with `TransactionError::NonStandardInputs`, whose score is 0.

### Changed

- The block and mempool transaction verifiers verify V7 transactions ([ZIP 248](https://zips.z.cash/zip-0248)), and accept the valid ones from NU8. V7 is a valid version from NU8, the rules that `zcash_primitives` checks must hold, and the stated transparent value pool delta must be the spent values minus the outputs. Each transparent input, Sapling spend, Orchard action and Ironwood action, and each binding signature, is verified against its own ZIP 248 signature hash. A transparent signature must have the `SIGHASH_ALL` hash type. Sapling, Orchard and Ironwood proofs are verified like those of a V6 transaction. From NU8, the semantic block verifier accepts a block whose coinbase transaction is a V7 transaction with a coinbase bundle, which has no transparent input: `transaction::check::has_inputs_and_outputs` counts the coinbase bundle as an input, and the coinbase rules of the earlier versions apply to it. Its coinbase bundle must state the block's subsidy and the lockbox deposits of the block's funding streams, and its fee entry must be the total fees of the block's other transactions. `coinbase_is_first` rejects a block that has a coinbase bundle in a later transaction with `TransactionError::CoinbaseAfterFirst`, and a block whose V7 coinbase transaction states a height above `Height::MAX` with `BlockError::MissingHeight`. A coinbase transaction of an earlier version stays valid from NU8. The mempool transaction verifier rejects a V7 coinbase transaction with `TransactionError::CoinbaseInMempool`, like every coinbase transaction. From NU8, a V7 transaction can remove value from circulation with a [ZIP 233](https://zips.z.cash/zip-0233) amount, which counts as an output in `transaction::check::has_inputs_and_outputs`. A V7 transaction whose ZIP 233 value pool delta is positive, which would add value, is rejected with `TransactionError::V7NsmAddsValue`, which penalizes the peer that sent it.
- Raised the MSRV to 1.91.

## [21.0.0] - 2026-12-07

### Changed

- Updated the following local packages: zebra-script, zebra-state, zebra-node-services, zebra-chain

## [20.0.0] - 2026-12-01

### Breaking Changes

- Changed the block verifier from `router::init` to trust the `mempool` service passed to `router::init` for consensus. It asks the service for a block's transactions with `mempool::Request::VerifiedTransactionsForBlock`, skips the transaction verifier for the ones it reuses, checks only the rules that depend on the block for them, and adds their miner fees and signature operation counts from the response to the block's totals. A custom mempool service must answer with no transactions, or, when the block's parent is its last seen tip, only with the `VerifiedUnminedTx`s that the mempool transaction verifier from `router::init` returned, unmodified apart from the `time` and `height` that the mempool sets, with the tip height that each one was verified at as `height`. A later fee change, such as a fee delta for prioritisation, must be kept in a separate field, not in `miner_fee`.
- Removed `impl From<libzcash_script::Error> for TransactionError`, because transparent scripts are now verified with the Rust `zcash_script` interpreter.

### Added

- Exported the `coinbase_is_first`, `difficulty_is_valid`, `difficulty_threshold_is_valid`, `equihash_solution_is_valid` and `merkle_root_validity` block checks from the crate root.
- Added `metrics::describe()`, which describes every metric the crate records, with its unit and a one-line description, `metrics::LABELS`, which lists the label keys of each labelled metric, and `metrics::register_failure_counters()`, which registers the signature and proof failure counters in `metrics::FAILURE_COUNTERS` at zero.
- Added the `zebra.consensus.block.phase.duration_seconds` histogram, which the block verifier records for its block checks, transaction verification, and state commit phases, with a `phase` label. Block proposals are not recorded.

### Changed

- Flush proof and signature batches after 5 ms of idle input while preserving the 100 ms maximum batch latency ([#11673](https://github.com/ZcashFoundation/zebra/pull/11673)).
- Precompute Orchard tree hash tables during verifier initialization; the existing background startup handle covers checkpoint verification and table construction ([#11846](https://github.com/ZcashFoundation/zebra/pull/11846)).
- The semantic block verifier keeps the validation results of block proposals, and commits a solved proposal after checking its proof of work and time, without verifying its transactions again.
- Successful transparent script verifications are cached for the same transaction, spent outputs and network upgrade, without skipping other block checks. The cache uses `parking_lot 0.12` and reports under `zebra.consensus.cache.*` with the `transparent_script` verifier label ([#11939](https://github.com/ZcashFoundation/zebra/pull/11939)).
- The semantic block verifier sends `zebra_state::Request::MiningCandidate` to its state service for a block once its proof of work, Merkle root, time, coinbase position and subsidy are checked, while its transactions are still being verified. It ignores an error response, but a custom or mock state service has to answer the request.
- The block verifier accepts the validation result that `zebra_state::Response::ValidBlockProposal` now carries.
- The block verifier no longer asks the state whether a block with the header of a validated proposal is known: the state rejects a duplicate block when it commits it.
- Raised the minimum versions of `halo2_proofs` to 0.4.2, `groth16` to 0.2.2 and `bls12_381` to 0.9.2, which the Orchard, Sapling and Sprout proof verifiers use.

### Security

- The Halo2 and Sapling verifiers run at most one single-item verification per Rayon thread after a batch fails, and a Sapling bundle that fails its checks no longer has its proofs validated on the Rayon pool ([GHSA-64rh-c68m-hq57](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-64rh-c68m-hq57)).

## [19.0.0] - 2026-11-16

### Breaking Changes

- Builds against the `zebra-chain` value-balance methods that take `HashMap<OutPoint, U: AsRef<Utxo>>`; `zebra-chain` types appear in the public API, so upgrade both together.
- New `TransactionError::NonStandardSigops` variant: exhaustive matches on `TransactionError` need to handle it.

### Added

- Added `error::TransactionError::NonStandardSigops { sigops }` and `transaction::check::MAX_STANDARD_TX_SIGOPS`.
- Added `block::check::body_matches_header()`, and `is_body_header_mismatch()` on `VerifyBlockError`, `VerifyCheckpointError` and `RouterError`.

### Changed

- Remove unused dependencies and restrict test-only dependencies to development builds.

### Security

- `MempoolTxVerifier` now checks nullifiers and anchors against the best chain tip before it queues proof and signature verification, so a transaction rejected by that check no longer reaches the batch verifiers, and an error that doesn't score can no longer return while an invalid proof from the same transaction is still being verified ([GHSA-2wx4-g5cf-32pf](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-2wx4-g5cf-32pf)).
- Check that a block's header commits to its coinbase height before the checkpoint and semantic verifiers use that height, so a body with a rewritten height is rejected as not matching its header, instead of being dropped as already verified or finished, or checked or queued at another height ([GHSA-g9rc-89v4-hhvf](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-g9rc-89v4-hhvf), [GHSA-hvw5-x88g-2q8w](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-hvw5-x88g-2q8w)).
- The mempool transaction verifier rejects transactions with more than `MAX_STANDARD_TX_SIGOPS` legacy and P2SH signature operations before script verification, instead of verifying every signature first ([GHSA-423j-2vj4-j5x4](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-423j-2vj4-j5x4)). Thanks to @janneh2000 for reporting the issue.
- Limit blocks queued for checkpoint verification to about 4 GB of estimated block memory, and limit the blocks kept alive by queued, committing, cancelled, or failed requests to four per configured checkpoint gap or 2,000 blocks, whichever is greater. Both limits count estimated block sizes, not the process's measured memory. When the queue is full, the verifier keeps the blocks linked to the next checkpoint and returns `VerifyCheckpointError::QueuedLimit`, which doesn't score the peer, for the requests it drops or rejects ([GHSA-8qxv-5f2c-452c](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-8qxv-5f2c-452c)).

## [18.0.0] - 2026-10-22

### Breaking Changes

- Updated `zcash_primitives` and `zcash_proofs` to 0.31.0, `zcash_transparent` to 0.11.0 and `zcash_protocol` to 0.11.0 ([#11614](https://github.com/ZcashFoundation/zebra/pull/11614), [#11784](https://github.com/ZcashFoundation/zebra/pull/11784), [#11877](https://github.com/ZcashFoundation/zebra/pull/11877)).
- Updated to the new major versions of `zebra-chain`, `zebra-state`, `zebra-script` and `zebra-node-services`, whose types appear in the public API.

### Changed

- `CheckpointVerifier` queues the children of a checkpoint block that failed to commit again, so only the invalid block needs to be submitted again. It sends verified blocks to the state in height order, and ignores late commit failures from before its last reset.
- Raised the MSRV to 1.89.

### Fixed

- `tx_transparent_coinbase_spends_maturity()` computes the transaction's coinbase spend restriction once instead of once per spent outpoint, removing an O(inputs × outputs) cost.

### Security

- `CheckpointVerifier` now resets its progress to the state tip after a failed checkpoint block commit even if the caller dropped the verify future ([GHSA-2w9f-9wx8-f5c8](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-2w9f-9wx8-f5c8)).
- Converted failed transparent script checks into `TransactionError::Script`, so they get its misbehaviour score of 100. Previously, every transparent script failure became an unscored `InternalDowncastError` ([GHSA-jq45-ghw5-v37x](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-jq45-ghw5-v37x)).

## [17.0.0] - 2026-10-01

### Breaking Changes

- [ZIP 218](https://zips.z.cash/zip-0218) shielded action limits, enforced from NU7 activation before coinbase output recovery: at most 330 actions per Orchard or Ironwood pool, 300 Sapling inputs plus outputs, and zero Sprout JoinSplits per block. The shared budget requires Orchard actions + Ironwood actions + Sapling inputs and outputs + twice the JoinSplit count to be at most 330. Adds `block::check::shielded_action_limits_are_valid`, `block::{ORCHARD_BLOCK_ACTION_LIMIT, SAPLING_BLOCK_IO_LIMIT, SPROUT_BLOCK_JOIN_SPLIT_LIMIT, GLOBAL_SHIELDED_BUDGET}`, and shared `block::ShieldedActionCounts` accounting for template builders. Struct literals must include the public `ironwood_actions` field; exhaustive error matches must handle `BlockError::TooManyShieldedActions`. ([#11529](https://github.com/ZcashFoundation/zebra/pull/11529))
- Removed `block::subsidy` and the crate-root `funding_stream_address` re-export. Use `zebra_chain::parameters::subsidy::funding_stream_address` ([#11530](https://github.com/ZcashFoundation/zebra/pull/11530)).
- Exhaustive matches on `error::TransactionError` must handle the new `TooManyShieldedActions { pool, count, limit }` variant. NU7 mempool admission rejects transactions exceeding a ZIP 218 block budget before state access or proof verification; these policy rejections have zero peer misbehavior score ([#11529](https://github.com/ZcashFoundation/zebra/pull/11529)).
- Updated `zcash_primitives` and `zcash_proofs` to 0.31.0-pre.0 for NU7, along with `orchard` 0.16, `sapling-crypto` 0.9, `halo2_proofs` 0.4, `bellman` 0.15, `bls12_381` 0.9, `jubjub` 0.11, `reddsa` 0.6, `redjubjub` 0.9, `zcash_script` 0.6 and `libzcash_script` 0.2. Groth16 types now come from the `groth16` 0.2 crate instead of `bellman::groth16`, so `groth16::Item` converts from `groth16::batch::Item` and `groth16::SPROUT` holds `groth16` verifying keys. `ed25519::Item` is built from `ed25519-zebra` 5.0.0 types ([#11559](https://github.com/ZcashFoundation/zebra/pull/11559)).

### Changed

- From the configured NSM reissuance height, block verification leaves subsidy, funding-stream, and miner-fee validation to contextual state verification against the exact parent NSM balance; before that height semantic verification retains those checks ([#11454](https://github.com/ZcashFoundation/zebra/pull/11454), [#11530](https://github.com/ZcashFoundation/zebra/pull/11530)).

## [16.0.0] - 2026-09-23

### Breaking Changes

- `zebra-chain`'s `Transaction` type is now a newtype over `zcash_primitives::transaction::Transaction`, and appears throughout this crate's public API ([#10461](https://github.com/ZcashFoundation/zebra/pull/10461)).
- Replaced `groth16::Item::from_joinsplit` with `groth16::joinsplit_to_item`, which takes the `zcash_primitives` `JsDescription` that transactions now carry. The `groth16::Description` trait and `groth16::DescriptionWrapper` are removed, leaving a single JoinSplit primary-input encoder: the one the verifier uses ([#10461](https://github.com/ZcashFoundation/zebra/pull/10461)).

### Added

- A `fuzzing` feature, off by default, which makes the `block` module public for the coverage-guided fuzz harnesses in `zebra-fuzz/`. It activates no dependencies and leaves default and release builds unchanged ([#11221](https://github.com/ZcashFoundation/zebra/pull/11221)).
- `sapling_prover()`, which returns the shared Sapling prover, so callers that build Sapling outputs do not have to parse the bundled Sapling parameters again ([#11337](https://github.com/ZcashFoundation/zebra/pull/11337)).
- `is_auth_commitment_mismatch()` on `VerifyBlockError`, `VerifyCheckpointError` and `RouterError`, forwarding to `zebra_state::ValidateContextError::is_auth_commitment_mismatch()`, and `is_descendant_of_auth_commitment_mismatch()` on `VerifyBlockError` and `RouterError`.

### Changed

- Orchard, Ironwood, and Sapling bundle verification results are cached, so a proof or signature verified when its transaction entered the mempool is not verified again when the block that mines it arrives. The public Halo2 verifier API is unchanged. Each cache reports hits, misses, inserts, evictions and size under `zebra.consensus.cache.*` ([#11380](https://github.com/ZcashFoundation/zebra/pull/11380)).

### Fixed

- The checkpoint verifier now resets its progress to the state tip only when a block it accepted fails to commit to the state. It used to reset on any error, including rejections of side-chain, duplicate, or invalid blocks, which could rewind it below the last verified checkpoint while a checkpoint range was still committing and stall verification until the skipped blocks were submitted again ([#11385](https://github.com/ZcashFoundation/zebra/pull/11385)).

### Security

- `misbehavior_score()` now returns 100 for a block that contains duplicate transactions, so `error::BlockError::DuplicateTransaction` is scored like the other definitive block-validity violations. The score reported by `router::RouterError`, `VerifyBlockError`, and `VerifyCheckpointError` for this error changes from 0 to 100 ([#11157](https://github.com/ZcashFoundation/zebra/pull/11157)).
- `VerifyCheckpointError::misbehavior_score()` now unwraps the boxed `CommitCheckpointVerifiedError`, mirroring `is_duplicate_request()`, so misbehaviour scores from contextual validation reach the syncer during checkpoint sync. Checkpoint verification only checks the block hash, so a block body forged to keep that hash reaches contextual validation on the checkpoint path too, and its score was previously lost ([GHSA-3c94-hf7p-g5mf](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-3c94-hf7p-g5mf)). Thanks to @ouicate for reporting the issue.

## [15.0.0] - 2026-08-10

### Breaking Changes

- Split the unified transaction verifier API into separate
  `transaction::BlockTxVerifier` and `transaction::MempoolTxVerifier`
  services with dedicated request/response types
  ([#11095](https://github.com/ZcashFoundation/zebra/pull/11095)).
- Removed the unified verifier API ([#11095](https://github.com/ZcashFoundation/zebra/pull/11095)):
  - `transaction::Verifier`
  - `transaction::Request`
  - `transaction::Response`
- `transaction::BlockRequest::transaction_hash` must now be the hash of the request's
  `transaction`. It is used to build `BlockResponse::tx_id` instead of re-hashing the
  transaction, so a mismatched value yields a response identifying a different transaction.
  A debug assertion checks this in test and debug builds
  ([#11095](https://github.com/ZcashFoundation/zebra/pull/11095)).
- The second value returned by `router::init` and `router::init_test` is now a
  `transaction::MempoolTxVerifier` service and can no longer verify block
  transactions. Callers verifying transactions as part of block verification
  should construct a `transaction::BlockTxVerifier` directly.
  ([#11095](https://github.com/ZcashFoundation/zebra/pull/11095)).

### Added

- `transaction::BlockTxVerifier` and `transaction::MempoolTxVerifier`
  ([#11095](https://github.com/ZcashFoundation/zebra/pull/11095)).
- `transaction::BlockRequest`, `transaction::BlockResponse`,
  `transaction::MempoolRequest`, and `transaction::MempoolResponse`
  ([#11095](https://github.com/ZcashFoundation/zebra/pull/11095)).

## [14.0.1] - 2026-07-27

### Changed

- Updated `zcash_primitives` and `zcash_proofs` to 0.30, `zcash_keys` to 0.16, and
  `zcash_transparent` to 0.10
  ([#11111](https://github.com/ZcashFoundation/zebra/pull/11111)).
- `zebra-chain` dependency bumped to `11.3.0`.
- `zebra-node-services` dependency bumped to `9.1.2`.
- `zebra-script` dependency bumped to `10.1.2`.
- `zebra-state` dependency bumped to `12.0.1`.

## [14.0.0] - 2026-07-24

### Changed

- Requires `zebra-state` 12.0.0, whose types appear in this crate's public API
  (`error::BlockError`, `error::TransactionError`, and the state service bounds on
  `router::init` and the verifiers).

## [13.0.0] - 2026-07-22

### Added

- `error::TransactionError`:
  - `Halo2VerificationFailed`
  - `SaplingVerificationFailed`

### Changed

- `zebra-state` dependency bumped to `11.1.1`.

### Removed

- `transaction::Verifier::check_maturity_height` is now private
  ([#10843](https://github.com/ZcashFoundation/zebra/pull/10843)).

### Security

- Check the ZIP-317 mempool rules before verifying a transaction's shielded proofs, so an
  underpaying transaction is rejected before the expensive cryptographic checks run
  ([#11053](https://github.com/ZcashFoundation/zebra/pull/11053)).
- Score failed shielded proof and signature verifications, and non-canonical Orchard and
  Ironwood proof sizes, as mempool misbehaviour, so a peer sending invalid shielded transactions
  is disconnected instead of repeatedly forcing their verification
  ([#11054](https://github.com/ZcashFoundation/zebra/pull/11054)).

## [12.0.1] - 2026-07-17

### Changed

- `zebra-state` dependency bumped to `11.1.0`.

## [12.0.0] - 2026-07-17

### Changed

- Requires `zebra-state` 11.0.0. `zebra-state` types (`error::ValidateContextError`,
  `request::Request`, `response::{Response, KnownBlock}`) appear in this crate's public API,
  so `zebra-state`'s major bump is breaking here too.
- `tower-batch-control` dependency bumped to `1.1.1`.
- `tower-fallback` dependency bumped to `0.2.43`.
- `zebra-chain` dependency bumped to `11.2.0`.
- `zebra-node-services` dependency bumped to `9.1.1`.
- `zebra-script` dependency bumped to `10.1.1`.

## [11.0.0] - 2026-07-10

### Added

- `error::TransactionError`:
  - `NonStandardInputs`
  - `NonStandardScriptSigNotPushOnly { input_index }`
  - `NonStandardScriptSigSize { input_index, size }`
- `transaction::check`:
  - `MAX_P2SH_SIGOPS`
  - `MAX_STANDARD_SCRIPTSIG_SIZE`
  - `are_inputs_standard`
  - `mempool_standard_input_scripts`
  - `standard_script_kind`

### Changed

- MSRV is now 1.88

### Security

- Mempool transactions with non-standard transparent inputs are now rejected before
  script verification, reducing DoS surface
  ([GHSA-84j3-rw4c-gqmj](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-84j3-rw4c-gqmj)).
  Thanks to @ouicate for reporting the issue. Script verification also now runs on
  the shared Rayon thread pool to avoid blocking the runtime.

## [10.0.0] - 2026-07-02

### Added

- `error::TransactionError`:
  - `CoinbaseHasEnableSpendsIronwood`
  - `CoinbaseHasOrchardActions`
  - `DuplicateIronwoodNullifier`
  - `IronwoodProofSize`
  - `NegativeOrchardValueBalance`
  - `NotEnoughIronwoodFlags`
  - `OrchardHasEnableCrossAddress`
- `transaction::check`:
  - `coinbase_orchard_component_empty`
  - `has_enough_ironwood_flags`
  - `orchard_cross_address_disabled`
  - `orchard_value_balance_non_negative`
- A third Orchard Action verifier era for the NU6.3 cross-address circuit:
  - `halo2::VERIFYING_KEY_NU6_3_ONWARD` and `halo2::VERIFIER_NU6_3_ONWARD`
  - `halo2::orchard_v6_verifier` (for v6 Orchard and Ironwood bundles) and `halo2::VerifierService`

### Changed

- Migrated to `zcash_primitives 0.29.0-pre.0` (and the rest of the librustzcash NU6.3
  pre-release wave: `orchard 0.15.0-pre.1`, `zcash_proofs 0.29.0-pre.0`,
  `zcash_protocol 0.10.0-pre.0`, `zcash_transparent 0.9.0-pre.0`).
- `error::TransactionError::NotEnoughFlags` renamed to `NotEnoughOrchardFlags`, for symmetry with
  the new `NotEnoughIronwoodFlags` variant.
- `halo2::VERIFIER_PRE_NU6_2` is now declared via the `halo2::VerifierService` alias (the
  underlying type is unchanged).
- The Orchard Action verifying keys are now named by circuit era rather than transaction version,
  because a bundle's key is selected by block era, not transaction version:
  - `halo2::VERIFYING_KEY_POST_NU6_2` renamed to `halo2::VERIFYING_KEY_NU6_2`, and
    `halo2::VERIFIER_POST_NU6_2` to `halo2::VERIFIER_NU6_2`.
  - `halo2::verifier_for` renamed to `halo2::orchard_v5_verifier_for`; from NU6.3 it routes v5
    Orchard bundles to the NU6.3 key (the same key as v6 Orchard and Ironwood).

## [9.0.1] - 2026-06-18

### Changed

- `zebra-state` dependency bumped to `9.0.1`

## [9.0.0] - 2026-06-10

### Changed

- Deferred pool balance change calculation moved out of the checkpoint verifier.
  `CheckpointVerifiedBlock::new()` no longer takes a `deferred_pool_balance_change`
  parameter; it is now computed by the finalized state on commit.
- `zebra-chain` dependency bumped to `10.0.0`.

## [8.0.0] - 2026-06-02

### Added

- `error::TransactionError::OrchardProofSize`.
- Per-Orchard-circuit verifying keys and batch verifiers: `VERIFYING_KEY_PRE_NU6_2`,
  `VERIFYING_KEY_POST_NU6_2`, `VERIFIER_PRE_NU6_2`, `VERIFIER_POST_NU6_2`, and `verifier_for()`
  to select the verifier for a network upgrade.

### Removed

- `VERIFYING_KEY` and `VERIFIER`; replaced by the per-circuit pairs above.

### Changed

- Enforce a canonical Orchard proof size from the NU6.2 network upgrade, and verify Orchard
  proofs against the fixed circuit's verifying key from NU6.2 onward.

## [7.0.0] - 2026-05-28

### Added

- `error::TransactionError`:
  - `Amount`, `Balance`, `CoinbaseConstruction`, `Io`, `Other`, `TryFromSlice` variants
  - `impl From<core::array::TryFromSliceError> for TransactionError`
  - `impl From<zcash_script::Error> for TransactionError`
  - `impl From<io::Error> for TransactionError`
  - `impl From<zcash_primitives::transaction::builder::Error> for TransactionError`
  - `impl From<zcash_protocol::value::BalanceError> for TransactionError`
  - `impl From<zcash_transparent::builder::Error> for TransactionError`
  - `impl From<zebra_chain::amount::Error> for TransactionError`

### Changed

- Misbehavior scoring expanded to attribute more error classes to the
  announcing peer
  ([GHSA-gvjc-3w7c-92jx](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-gvjc-3w7c-92jx),
  [GHSA-rj6c-83wx-jxf2](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-rj6c-83wx-jxf2),
  [GHSA-hwxr-r2v4-9f2p](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-hwxr-r2v4-9f2p)):
  - `VerifyBlockError::misbehavior_score()` now scores `Subsidy`,
    `Transaction`, and `Commit` (delegating where appropriate) in addition to
    `Equihash`.
  - `BlockError::misbehavior_score()` now scores `NoTransactions`,
    `BadMerkleRoot`, `WrongTransactionConsensusBranchId`, and
    `TooManyTransparentSignatureOperations` as `100`, and delegates on
    `Transaction`.
  - `TransactionError::mempool_misbehavior_score()` now also scores
    `LockedUntilAfterBlockHeight` and `LockedUntilAfterBlockTime` as `100`.
- `zebra-chain` dependency bumped to `8.0.0`.
- `zebra-node-services` dependency bumped to `6.0.0`.
- `zebra-script` dependency bumped to `7.0.0`.
- `zebra-state` dependency bumped to `7.0.0`.

## [6.0.0] - 2026-05-01

### Added

- `groth16`:
  - `Item::from_joinsplit(joinsplit, joinsplit_pub_key) -> Result<Self, TransactionError>`,
    replacing the removed `Description`-based conversions.

### Removed

- `groth16` (trimmed after the Sapling migration to `bellman`-free verification):
  - `DescriptionWrapper`
  - `SAPLING`
  - `Description` trait
  - `impl Description for (&sprout::joinsplit::JoinSplit<Groth16Proof>, &VerificationKeyBytes)`
  - `impl TryFrom<DescriptionWrapper<&T>> for Item` (use `Item::from_joinsplit` instead).

## [5.0.2] - 2026-04-17

This release fixes an important security issue:

- [CVE-2026-40880: Cached Mempool Verification Bypasses Consensus Rules for Ahead-of-Tip Blocks](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-xvj8-ph7x-65gf)

The impact of the issue for crate users will depend on the particular usage;
if you use it as a building block for a consensus node, you should update.

## [5.0.1] - 2026-03-25

This release fixes an important security issue:

- [CVE-2026-34377: Consensus Failure via Crafted V5 Authorization Data](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-3vmh-33xr-9cqh)

The impact of the issue for crate users will depend on the particular usage;
if you use it as a building block for a consensus node, you should update.

### Added

- ZIP-235 support under the `zcash_unstable = "zip235"` flag

## [5.0.0] - 2026-03-12

### Added

- `block::subsidy::funding_stream_address`
- `impl From<zebra_chain::amount::Error> for error::BlockError`

### Removed

- `block::subsidy::new_coinbase_script`
- `block::subsidy::funding_streams`

## [4.0.0] - 2026-02-05

### Breaking Changes

- `zebra-state` bumped to 4.0.0
- `zebra-chain` bumped to 5.0.0
- `zebra-script` bumped to 4.0.0
- `zebra-node-services` bumped to 3.0.0
- `VerifyBlockError::Commit` now contains `CommitBlockError` instead of `BoxError`.

### Added

- `VerifyBlockError::StateService` variant with `hash` and `source` fields.

## [3.1.2] - 2026-01-21 - Yanked

This should have been a major release, see 4.0.0.

Dependencies updated.

## [3.1.1] - 2025-11-28

No API changes; internal dependencies updated.

## [3.1.0] - 2025-11-17

### Added

- Added `BlockVerifierService` helper trait for convenience when constraining generic type parameters ([#10010](https://github.com/ZcashFoundation/zebra/pull/10010))

## [3.0.0] - 2025-10-15

In this release, the Sapling parameters were refactored ([#9678](https://github.com/ZcashFoundation/zebra/pull/9678)),
and the Sapling verifiers now use the `BatchValidator`. The transaction verifier was also updated to use
`orchard::bundle::BatchValidator` ([#9308](https://github.com/ZcashFoundation/zebra/pull/9308)).

Additionally, the checkpoint logic was moved out of `zebra-consensus` into `zebra-chain`
to simplify configuration in testnet and regtest modes. ([#9888](https://github.com/ZcashFoundation/zebra/pull/9888))

### Breaking Changes

- Removed public statics used for Groth16 verification:
  - `SPEND_VERIFIER`
  - `OUTPUT_VERIFIER`
- Removed or renamed public structs:
  - `zebra_consensus::groth16::Groth16Parameters`
  - `zebra_consensus::groth16::GROTH16_PARAMETERS`
  - `zebra_consensus::CheckpointList`
  - `zebra_consensus::halo2::BatchVerifier`
- Removed public trait:
  - `zebra_consensus::ParameterCheckpoint`
- Moved checkpoint configuration and related structures to zebra-chain.

## [2.0.0] - 2025-08-07

Support for NU6.1 testnet activation.

### Breaking Changes

- Renamed `legacy_sigop_count` to `sigops` in `BlockError::TooManyTransparentSignatureOperations` and `transaction::Response::Block`.

## [1.0.0] - 2025-07-11

First "stable" release. However, be advised that the API may still greatly
change so major version bumps can be common.
