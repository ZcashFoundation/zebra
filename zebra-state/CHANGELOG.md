# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org).

## [23.0.0] - 2026-12-19

### Breaking Changes

- `ReadRequest` gains the `RawBlocksByHeightRange` and `FinalizedTip` variants, and `ReadResponse` gains `RawBlocks`. Consumers that match on them exhaustively must handle the new variants.
- Changed `ReadResponse::AddressesTransactionIds` from a tuple variant to a struct variant `{ tx_ids, tip }`. Update matches and constructors to use the named fields.
- Added `ReadRequest::BestChainNextDifficulty` and `ReadResponse::BestChainNextDifficulty` variants; update exhaustive matches on `ReadRequest` and `ReadResponse`.
- Changed `ReadResponse::AddressBalance` to include `tip: Option<(block::Height, block::Hash)>`. Update matches and constructors to include the `tip` field.
- Changed `ReadResponse::PqKeyBalance` to include `tip: Option<(block::Height, block::Hash)>`, `ReadResponse::PqKeysTransactionIds` from a tuple variant to a struct variant `{ tx_ids, tip }`, and `PqKeyUtxos::new` to take the tip as a third argument. Update matches and constructors to use the named fields and pass the tip ([#12840](https://github.com/ZcashFoundation/zebra/issues/12840)).

### Added

- Added `ReadRequest::RawBlocksByHeightRange { start, count }`, which returns finalized blocks as their raw consensus serializations in `ReadResponse::RawBlocks`, at most `MAX_RAW_BLOCKS_RESULTS` blocks and `MAX_RAW_BLOCKS_BYTES` at a time, and `ReadRequest::FinalizedTip`, which returns the finalized tip in `ReadResponse::Tip`.
- `ReadResponse::AddressesTransactionIds` now includes `tip: Option<(block::Height, block::Hash)>` captured from the same state snapshot as `tx_ids`.
- Added `ReadRequest::BestChainNextDifficulty` to query the best chain's next-block standard proof-of-work difficulty without cloning `NonFinalizedState` or reading the history tree.
- `ReadResponse::AddressBalance` now includes `tip: Option<(block::Height, block::Hash)>` captured from the same state snapshot as `balance` and `received`.
- `ReadResponse::PqKeyBalance`, `ReadResponse::PqKeysTransactionIds` and `ReadResponse::PqKeyUtxos` now include the tip height and hash of the chain snapshot they were read from, like the transparent address responses. Added `PqKeyUtxos::last_height_and_hash` to read it from `PqKeyUtxos` ([#12840](https://github.com/ZcashFoundation/zebra/issues/12840)).

### Changed

- `ReadRequest::UsageInfo` now returns a cached disk usage estimate. Primary databases refresh it about every 30 seconds, and read-only secondaries each time they catch up with the primary.

### Fixed

- Fixed `NonFinalizedBlocksListener` tasks leaking until the next state update after their receiver is dropped.

## [22.0.0] - 2026-12-15

### Breaking Changes

- Added `Request::PreciousBlock` and `Response::Precious` to prefer an equal-work tip until it is extended or invalidated, or the node restarts; exhaustive request and response matches must handle the new variants.
- Added a `shielded_pool_freezes` argument to `init`. The returned `ChainTipChange` resets at each freeze height, like at a network upgrade activation, so the freeze heights must be the ones that the verifiers apply.

### Added

- Prefer an equal-work tip through `Request::PreciousBlock`, receive its selection result through `Response::Precious`, and match its errors with the exported `PreciousError`.
- Added `ReadStateService::check_stored_chain_shielded_pool_freezes`, which checks that the finalized blocks follow the shielded pool freezes, and records the check next to the database. `init` doesn't restore a non-finalized block in a frozen pool from the non-finalized state backup.

## [21.0.0] - 2026-12-11

### Fixed

- Fixed a panic when invalidating a block at or below the height where its chain last forked with the `progress-bar` feature enabled.

## [20.0.0] - 2026-12-10

### Breaking Changes

- Database format v30.0.0 also stores the kind of each transparent coin. A legacy coin's `utxo_by_out_loc` record keeps its v29 bytes. A post-quantum (PQ) coin's record is its value with the top bit set, then its format, scheme and commitment, and a v29 reader panics on it. Blocks where a legacy input spends a PQ coin, or a PQ input spends a legacy coin, fail with the new `ValidateContextError::TransparentSpendKindMismatch`, which scores the sending peer 100. `ReadResponse::SpentOutputs` includes the PQ coins that PQ inputs spend. `IntoDisk` is implemented for `transparent::Utxo`.
- The state indexes post-quantum (PQ) transparent coins and their transactions by the 34-byte lookup key of each coin's lock: its format, scheme and commitment. Key balances go in the new `balance_by_pq_key` column family, which joins database format v30.0.0, and key location rows share `utxo_loc_by_transparent_addr_loc` and `tx_loc_by_transparent_addr_loc` with address rows. Added `ReadRequest::PqKeyBalance`, `ReadRequest::TransactionIdsByPqKeys` and `ReadRequest::UtxosByPqKeys`, with the `ReadResponse::PqKeyBalance`, `ReadResponse::PqKeysTransactionIds` and `ReadResponse::PqKeyUtxos` responses and the `PqKeyUtxos` type. Code matching exhaustively on `ReadRequest` or `ReadResponse` must handle the new variants. `DiskWriteBatch::prepare_block_batch` and `DiskWriteBatch::prepare_transparent_transaction_batch` take the PQ key balances before the block. Added `ZebraDb::partial_finalized_pq_balance`, which returns an error instead of panicking if a concurrent block commit makes the balances add up to more than `MAX_MONEY`.
- Updated `sapling-crypto` to 0.10.0-pre.0, whose `Node` appears in `ReadResponse::SaplingSubtrees`.

### Added

- Exported `AddressUtxos`, so code outside `zebra-state` can build a `ReadResponse::AddressUtxos`.

### Changed

- Changed the count of spent transparent outputs behind the `state.finalized.cumulative.transparent_prevouts` metric to the number of inputs that spend a previous output, so that it counts a finalized block whose coinbase transaction has no transparent input. That is a V7 coinbase transaction ([ZIP 248](https://zips.z.cash/zip-0248)). The count is unchanged for every block with an earlier coinbase transaction.
- Upgraded the state database to v30 to store the Future Dev and Legal Defense Fund (FDLDF) lockbox balance. Existing v29 caches are reused without a resync. Downgrading is not supported, so back up the v29 cache before upgrading, and upgrade direct database readers with the writer.
- Raised the MSRV to 1.91.

### Fixed

- The address balance, UTXO and transaction ID reads now retry with a new best chain when finalization drops the fork they read, instead of applying the dropped fork's changes.
- Published non-finalized state and chain-tip updates before replying to block invalidation and reconsideration requests, so callers cannot observe stale tips or balances immediately afterward.
- Reported the finalized FD-LDF lockbox balance in `state.finalized.value_pool.fdldf` and included it in `state.finalized.chain_supply.total`.

## [19.0.0] - 2026-12-07

### Breaking Changes

- Added `ReadRequest::RawBlock`, `ReadRequest::AnyChainRawTransaction`, `ReadResponse::RawBlock`, and `ReadResponse::RawTransaction`. Code matching exhaustively on `ReadRequest` or `ReadResponse` must handle the new variants.

### Added

- Added `ReadRequest::RawBlock`, `ReadRequest::AnyChainRawTransaction`, `ReadResponse::RawBlock`, `ReadResponse::RawTransaction`, `ZebraDb::serialized_block`, `ZebraDb::serialized_transaction`, and `RawBytes::into_raw_bytes` to serve finalized blocks and transactions directly from stored bytes without deserializing them.
- Added `LatestChainTip::best_tip_block`, which returns the best chain tip block, including its parent hash.

### Changed

- Raised the ideal process open file descriptor limit (`IDEAL_OPEN_FILE_LIMIT`) from 1024 to 16384 so RocksDB `max_open_files` and P2P/RPC/gRPC sockets are not capped to 488 each on Linux hosts with a 1024 default soft limit ([#12661](https://github.com/ZcashFoundation/zebra/issues/12661)).

### Fixed

- Bounded state database format upgrades and detailed format validation to the running database version

## [18.0.0] - 2026-12-01

### Breaking Changes

- Added the `ReadRequest::CheckBestTipHeader` and `ReadRequest::CheckBestTipBlockCommitments` requests and the `ReadResponse::ValidBestTipHeader` and `ReadResponse::ValidBestTipBlockCommitments` responses, which check a header or block that extends the best tip without committing it; exhaustive matches must handle them.
- Added `Request::MiningCandidate`, `ReadRequest::MiningCandidate` and `ReadRequest::MiningCandidateChanges`, their responses, and the `MiningCandidateGuard` and `MiningCandidateChanges` types, which give miners work on a block as soon as its proof of work is checked. Exhaustive matches on the request and response enums must handle the new variants.
- Added `Request::CommitContextuallyVerifiedBlock` and `ContextuallyVerifiedBlock::rebind`, which commit a block that was validated as a block proposal and then solved, without validating it again. `Response::ValidBlockProposal` and `ReadResponse::ValidBlockProposal` now carry the proposal validation result.

### Added

- Added `metrics::describe()`, which describes every metric the crate records, with its unit and a one-line description, and `metrics::LABELS`, which lists the label keys of each labelled metric.
- Added `From<&ContextuallyVerifiedBlock>` for `ChainTipBlock`, which builds a chain tip block without taking or copying the verified block.
- Added the `state.block_writer.phase.duration_seconds` histogram, which times each phase of committing a checkpoint-verified block, with a `phase` label. `LatestChainTip` now implements `ChainTip::best_tip_changed_at`.
- Added `MiningCandidateGuard::new_for_tests`, with the `proptest-impl` feature.

## [17.0.0] - 2026-11-16

### Breaking Changes

- Contextually verified blocks share their `new_outputs` and `spent_outputs` maps through `Arc`, and value balances use the `zebra-chain` API that accepts `HashMap<OutPoint, U: AsRef<Utxo>>`; `zebra-chain` types appear in the public API, so upgrade both together. `ContextuallyVerifiedBlock::with_block_and_spent_utxos` now requires its spent-output map to include every transparent input's UTXO, including outputs created by earlier transactions in the same block; it no longer fills these entries from the block's new outputs.
- Finalized block, block-and-size, and tip-block reads now return `Result<Option<_>, BlockReadError>`: handle incomplete primary data separately from unknown blocks. State service body requests propagate the same typed errors. Secondary readers return `None` until all required data is visible.
- Remove the `elasticsearch` feature, the `Config::elasticsearch_url`, `elasticsearch_username` and `elasticsearch_password` fields, the `FinalizedState::elastic_db` and `elastic_blocks` fields, the `FinalizedState::elasticsearch` method, the `enable_elastic_db` argument of `FinalizedState::new`, and `RedactedString`.
- Return `ChainTipBlock` instead of `CheckpointVerifiedBlock` from `FinalizedState::commit_finalized`, moving created outputs into the database commit instead of copying them. Callers should use the returned chain-tip summary rather than the consumed checkpoint block.
- Added `CommitBlockError::OrphanQueueFull`, which exhaustive matches on `CommitBlockError` must handle.
- The non-finalized `Chain::tx_loc_by_hash` field is no longer public. Its transaction, spend, and nullifier indexes are persistent maps, so committing a block or forking a chain no longer copies them.
- Removed `Chain::partial_transparent_indexes` and the `TransparentTransfers` type with its `is_empty`, `balance`, `received`, `tx_ids`, `created_utxos`, and `spent_utxos` methods. Non-finalized address changes are now stored per block; use `Chain::partial_transparent_balance_change`, `partial_transparent_utxo_changes`, `partial_transparent_spent_utxo_count`, or `partial_transparent_tx_ids` instead.

### Added

- Added `BlockReadError` to distinguish incomplete stored block bodies from unknown blocks.
- Added `SemanticallyVerifiedBlock::retained_bytes()`, which estimates the memory a block keeps alive, and `CommitBlockError::OrphanQueueFull` with its `new_orphan_queue_full()` constructor, which the state returns for blocks it drops from a full queue.
- Added the `ValidateContextError::NonSequentialFinalizedChild` variant.
- Added `MAX_NON_FINALIZED_INDEX_ENTRIES` and `MAX_NON_FINALIZED_INDEX_ENTRIES_TEST_NETWORKS`, which limit the combined size of the non-finalized chain indexes on Mainnet and on test networks.
- Added the `state.memory.index.entries`, `state.memory.best.chain.index.entries`, `state.memory.fork.evicted.count`, `state.memory.backup.restored.block.count`, and `state.memory.backup.restore.duration_seconds` metrics.

### Changed

- Avoid formatting whole verified blocks into commit spans; retain compact height and hash context.
- Move per-input, per-transaction, and tip getter spans to TRACE and state request spans to DEBUG; reuse known block hashes in commit spans. Log events are unchanged.
- Reduce allocations and script copies when indexing transparent transactions in non-finalized blocks.
- An ephemeral database keeps its format version file in its own temporary directory and creates no other temporary directories. `database_format_version_on_disk` returns `Ok(None)` for an ephemeral config, since its database is only created when opened.
- Changed `constants::LOCK_FILE_ERROR` to match only the panic raised when another process holds the state database lock, instead of RocksDB lock error text.
- Reduce build dependencies while retaining UTC timestamp support.
- The state service stops holding a copy of a sent block's transparent outputs once the block is committed, and doesn't copy the outputs of blocks restored from the non-finalized backup.

### Fixed

- Fixed the database open panic reporting every I/O error as a lock conflict: it now includes the RocksDB error, and only suggests checking for another zebrad process when the database lock is actually held.
- Fixed read-only state databases leaving their secondary RocksDB directory in the system temporary directory: it is now removed when the database is dropped.

### Security

- `ReadRequest::AddressBalance` no longer copies the whole non-finalized chain to skip the blocks that are also in the finalized state. It now reads the balance changes of the requested addresses above the finalized tip from the shared chain, so concurrent requests can no longer run the node out of memory when a recent block has many transparent outputs ([GHSA-hj54-2mfv-4xg8](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-hj54-2mfv-4xg8)).
- `ReadRequest::UtxosByAddresses` and `ReadRequest::TransactionIdsByAddresses` now collect at most `max_entries` non-finalized UTXOs and transaction IDs, instead of copying all the recent UTXOs and transactions of the requested addresses on every request ([GHSA-hj54-2mfv-4xg8](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-hj54-2mfv-4xg8)).
- When the state receives a block it already queued under the same hash, it keeps each block body with the request that sent it, so each caller gets the result of its own body ([GHSA-7jvw-68q7-xfh4](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-7jvw-68q7-xfh4)).
- Limit the queue of blocks waiting for their parent blocks to 1,000 blocks and 320 MiB of estimated memory, failing childless blocks whose callers stopped waiting first, then the highest queued blocks, with `CommitBlockError::OrphanQueueFull` when it is full ([GHSA-8qxv-5f2c-452c](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-8qxv-5f2c-452c)).
- Reject queued non-finalized blocks that aren't at the next height after their finalized parent, with `ValidateContextError::NonSequentialFinalizedChild`, and switch from checkpoint commits to full validation only once the final checkpoint is written ([GHSA-m44m-9r8r-r64j](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-m44m-9r8r-r64j)).

## [16.0.0] - 2026-10-22

### Breaking Changes

- `ReadRequest::TransactionIdsByAddresses` takes an optional `max_entries`, which bounds the address index scan and returns the first transaction IDs in chain order. `ZebraDb::{address_transaction_locations, address_tx_ids, partial_finalized_transparent_tx_ids}` take the same optional limit ([#10686](https://github.com/ZcashFoundation/zebra/issues/10686)).

### Added

- `MAX_NON_FINALIZED_CHAIN_FORKS_TEST_NETWORKS`, the fork limit on test networks, also available from `constants` ([#11133](https://github.com/ZcashFoundation/zebra/issues/11133)).

### Changed

- Raised the MSRV to 1.89.

### Fixed

- The fork limit no longer evicts the chain just committed or the best chain, and equal-work ties evict the earliest-received chain. Test networks keep up to 100 forks instead of 10 ([#11133](https://github.com/ZcashFoundation/zebra/issues/11133)).
- Removing one of two queued or sent blocks with the same transaction no longer drops their shared outputs from the UTXO caches. Thanks to @ouicate for the report ([#11619](https://github.com/ZcashFoundation/zebra/issues/11619)).
- `check::utxo::transparent_spend()` computes each transaction's coinbase spend restriction once instead of once per spent outpoint, removing an O(inputs × outputs) cost at block commit.
- Reject invalidating the root of the only non-finalized chain without changing state, and handle empty non-finalized state when updating chain-tip notifications ([#11536](https://github.com/ZcashFoundation/zebra/issues/11536)).

### Security

- After a checkpoint block fails to commit, the state no longer reports the blocks above the finalized tip as known, so they can be downloaded again ([GHSA-9hq5-pfgc-cx5h](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-9hq5-pfgc-cx5h)).

## [15.0.0] - 2026-10-01

### Breaking Changes

- The state uses database format v29.0.0. Its registered upgrade automatically moves compatible v28 state into `state/v29` when no v29 database exists, without a resync or record migration. Legacy 48-byte value-pool and 52-byte block-info records remain readable with a zero NSM balance; new writes use 56 and 60 bytes. New block-info records append NSM after the existing pool-and-size prefix. Direct database readers must use a v29-compatible `zebra-state` dependency and be upgraded with the writer; v28 readers cannot read the wider records. Retain a v28 backup before upgrading for rollback: disabling `state.delete_old_database` does not preserve the directory that the upgrade moves. Manual directory renames are not a substitute for the supported upgrade. The public `zebra_state::IntoDisk::Bytes` associated type changes from `Vec<u8>` to `[u8; 60]` for `zebra_chain::block_info::BlockInfo`, and from `[u8; 48]` to `[u8; 56]` for `zebra_chain::value_balance::ValueBalance<NonNegative>`. The NSM reserve is seeded once at NU7 activation, persisted with each block, and excluded from issued supply. `GetBlockTemplateChainInfo::chain_value_pools` is now unconditional; update struct literals. Contextual invalid-subsidy errors score the sending peer 100 ([#11454](https://github.com/ZcashFoundation/zebra/pull/11454), [#11530](https://github.com/ZcashFoundation/zebra/pull/11530)).
- `ContextuallyVerifiedBlock::with_block_and_spent_utxos` now also requires the network and parent chain value pools. It performs accounting, not coinbase payout validation; callers must separately apply the contextual subsidy checks. Deferred-pool calculation propagates subsidy errors through `ValidateContextError::InvalidSubsidy` rather than substituting zero ([#11530](https://github.com/ZcashFoundation/zebra/pull/11530)).
- `ReadRequest::SolutionRate::num_blocks` is now `Option<usize>`: use `Some` for an explicit window or `None` to select the consensus averaging window after the requested height is clamped to the snapshotted tip ([#11529](https://github.com/ZcashFoundation/zebra/pull/11529)).
- `Config::{db_path, non_finalized_state_backup_dir}` include configured Testnet wire magic in storage namespaces. Resynchronize existing custom Testnets; Mainnet, public Testnet, and Regtest paths are unchanged. ([#11527](https://github.com/ZcashFoundation/zebra/pull/11527))
- `ReadRequest` and `ReadResponse`, which are not `#[non_exhaustive]`, gain `SpentOutputs` variants that return the transparent outputs spent by a block's non-coinbase inputs. Consumers that match on them exhaustively must handle the new variants. ([#11472](https://github.com/ZcashFoundation/zebra/pull/11472))
- Updated `sapling-crypto` to 0.9, whose `Node` appears in `ReadResponse::SaplingSubtrees` ([#11559](https://github.com/ZcashFoundation/zebra/pull/11559)).

### Changed

- From NU7 activation, the state credits the NSM with 60% of aggregate transaction fees, rounded down. From the configured NSM reissuance height, contextual payout validation uses the exact parent reserve and rejects coinbases that claim the withheld fees ([#11487](https://github.com/ZcashFoundation/zebra/pull/11487), [#11530](https://github.com/ZcashFoundation/zebra/pull/11530)).
- [ZIP 218](https://zips.z.cash/zip-0218) widens the difficulty averaging window from 17 to 102 blocks at NU7 ([#11529](https://github.com/ZcashFoundation/zebra/pull/11529)).
- `ReadRequest::ChainInfo` bounds timestamps by network-specific median-time rules and the local two-hour future limit, rejecting empty ranges. Testnet minimum-difficulty timestamps follow the candidate upgrade: six target spacings before NU7 and eighteen from NU7, requiring a gap strictly greater than 450 seconds under the approved amendment in [zips#1382](https://github.com/zcash/zips/pull/1382). Templates retain standard difficulty when the threshold exceeds the timestamp representation ([#11529](https://github.com/ZcashFoundation/zebra/pull/11529)).

## [14.0.0] - 2026-09-23

### Breaking Changes

- `zebra-chain`'s `Transaction` type is now a newtype over `zcash_primitives::transaction::Transaction`, and appears in this crate's public API ([#10461](https://github.com/ZcashFoundation/zebra/pull/10461)).
- Removed the `UpdateWith` implementations for Sprout, Sapling, Orchard and Ironwood shielded data. Nullifier bookkeeping happens directly in `Chain::update_chain_tip_with_block_except_trees` and its revert path, so those implementations were an unused second copy ([#10461](https://github.com/ZcashFoundation/zebra/pull/10461)).
- `ReadRequest::UtxosByAddresses` is now a struct variant, taking a `height_range` and an optional `max_entries` alongside the addresses. Both bound the index scan, so the work the query does is set by what the caller asks for rather than by the size of the addresses' UTXO sets ([#11239](https://github.com/ZcashFoundation/zebra/issues/11239)).
- `ReadRequest`, which is not `#[non_exhaustive]`, gains the `AnyChainSaplingTree`, `AnyChainOrchardTree` and `AnyChainIronwoodTree` variants. Consumers that match on `ReadRequest` exhaustively must handle them ([#10820](https://github.com/ZcashFoundation/zebra/pull/10820)).
- `SemanticallyVerifiedBlock` gains a public `received_time: Option<Instant>` field, the local time the block verifier received the block. Code constructing it literally must set it; use `None` for blocks that did not pass through the block verifier ([#11341](https://github.com/ZcashFoundation/zebra/pull/11341)).

### Added

- `NonFinalizedState` now reports `zcash.pool.value.zatoshis` and `zcash.pool.notes.created` gauges, labeled by pool `name`, for the best chain tip rather than the finalized state ([#11391](https://github.com/ZcashFoundation/zebra/pull/11391)).
- `ReadRequest::AnyChainSaplingTree`, `ReadRequest::AnyChainOrchardTree` and `ReadRequest::AnyChainIronwoodTree`, which look up a note commitment treestate by block hash in every non-finalized chain before falling back to the finalized state, like `ReadRequest::AnyChainBlock`. They stay correct when a reorg moves the block onto a side chain ([#10820](https://github.com/ZcashFoundation/zebra/pull/10820)).
- `ValidateContextError::is_auth_commitment_mismatch()`, which reports whether a block was rejected because its authorizing data does not match its header commitment. It is a dedicated predicate rather than a `misbehavior_score()` test, so callers are not coupled to scoring policy. Also `ValidateContextError::AncestorRejected`, which the state now returns for a queued block whose ancestor failed contextual validation, instead of a copy of the ancestor's error, with `ValidateContextError::for_descendant()` to build it, and `is_descendant_of_auth_commitment_mismatch()` on `ValidateContextError` and `CommitBlockError`.
- The concrete error type `AwaitUtxoError` for handling failed `AwaitUtxo` state requests ([#11205](https://github.com/ZcashFoundation/zebra/pull/11205)).
- `AwaitUtxoRequest`, which implements `MappedRequest` for `Request::AwaitUtxo` ([#11205](https://github.com/ZcashFoundation/zebra/pull/11205)).

### Changed

- Best-chain selection among non-finalized chains with equal cumulative work now prefers the chain whose tip block was received first, per the Zcash protocol specification ("To break ties between leaf blocks, a node will prefer the block that it received first"), with the tip block hash as the final tie-breaker. The block verifier stamps each block's receipt time, and the non-finalized `Chain` tracks its tip's stamp for the comparison ([#11341](https://github.com/ZcashFoundation/zebra/pull/11341)).

### Fixed

- `NonFinalizedBlocksListener` no longer sends blocks that several non-finalized chains share once per chain. Forks share every block below their fork point, so an initial send could queue up to `MAX_NON_FINALIZED_CHAIN_FORKS` copies of a chain up to `MAX_BLOCK_REORG_HEIGHT` blocks long, overflowing the channel buffer ([#11265](https://github.com/ZcashFoundation/zebra/issues/11265)).
- The non-finalized transparent `received` total (served by `getaddressbalance`) now saturates instead of overflowing. An address with enough non-finalized self-transfer churn could push its cumulative `received` counter past `u64::MAX`, panicking in debug builds and wrapping in release builds; it now matches the finalized path's saturating accounting ([#10556](https://github.com/ZcashFoundation/zebra/issues/10556)).

### Security

- A peer that serves a block whose authorizing data does not match its header commitment is now scored at the ban threshold. From NU5 onward the block hash and merkle root commit to transaction effects but not to authorizing data (ZIP-244), so a peer could reuse a canonical header with a forged body and keep the block hash unchanged. Such a body is only rejected by the contextual `hashBlockCommitments` check, whose suggested misbehaviour score was hard-coded to 0, so the peer was never scored and could repeat the forgery for free. `InvalidChainHistoryBlockTxAuthCommitment` now scores 100; every other contextual error keeps a score of 0, because it does not prove the serving peer misbehaved. Blocks queued behind a forged body are rejected with a distinct `AncestorRejected` error that scores 0, so the honest peers that served them are not banned along with the forger ([GHSA-3c94-hf7p-g5mf](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-3c94-hf7p-g5mf)). Thanks to @ouicate for reporting the issue.

## [13.0.0] - 2026-08-10

### Breaking Changes

- Requires `zebra-chain` 12.0.0 and `zebra-node-services` 10.0.0, whose types and service traits
  appear in this crate's public API.

### Fixed

- `init_read_only()` now returns `StateInitError::ReadOnlyEphemeralConflict` for a config with
  `ephemeral = true`, even when the configured `cache_dir` is missing or unreadable. Previously the
  cache directory was checked first, so this configuration error surfaced as
  `StateInitError::ReadOnlyCacheDirUnreadable`
  ([#11146](https://github.com/ZcashFoundation/zebra/pull/11146)).

## [12.0.1] - 2026-07-27

### Changed

- `zebra-chain` dependency bumped to `11.3.0`.
- `zebra-node-services` dependency bumped to `9.1.2`.

## [12.0.0] - 2026-07-24

### Breaking Changes

- `MinedTx` gains a public `best_chain_tip_hash: block::Hash` field, captured
  from the same chain snapshot used to compute `confirmations`. `MinedTx::new`
  now takes this hash as its fifth argument. Consumers should pin follow-up
  state queries to this hash (or to the resolved block hash) instead of issuing
  a separate `Tip` / `BestChainBlockHash` request. See
  [#10550](https://github.com/ZcashFoundation/zebra/issues/10550).
- `Config::elasticsearch_password` is now a `RedactedString` instead of a `String`. Config
  files are unaffected; code that reads the field needs `.as_str()`, and code that sets it
  needs `.into()`. Only applies to builds with the `elasticsearch` feature
  ([#11051](https://github.com/ZcashFoundation/zebra/pull/11051))

### Added

- `RedactedString`, a `String` wrapper whose `Debug` output is `[REDACTED]`, for config fields
  that hold secrets
  ([#11051](https://github.com/ZcashFoundation/zebra/pull/11051))

### Security

- The startup config dump no longer prints the Elasticsearch password. It previously appeared
  in cleartext in logs and journald on `elasticsearch`-feature builds with a password set
  ([#11051](https://github.com/ZcashFoundation/zebra/pull/11051))

## [11.1.1] - 2026-07-22

### Security

- Known block queries now clear notifications for rejected non-finalized blocks before
  checking sent hashes, allowing an honest block body with the same header hash to be
  retried immediately
  ([GHSA-x93j-mj2f-q338](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-x93j-mj2f-q338)).

## [11.1.0] - 2026-07-17

### Changed

- On Regtest, `expected_difficulty_threshold` now returns the fixed minimum
  difficulty (the `powLimit`) with no retargeting, matching zcashd's
  `fPowNoRetargeting`. Every Regtest block stays at the `powLimit`, so a zcashd
  sidecar following a Zebra Regtest chain accepts its headers instead of
  rejecting them as `bad-diffbits`
  ([#10952](https://github.com/ZcashFoundation/zebra/pull/10952)).
- Regtest now advances the block time minimally, keeping mined timestamps just
  above the median-time-past instead of clamping the current time into the valid
  range. This stops Regtest chain time from racing ~90 minutes per block and
  outrunning a following zcashd sidecar's acceptable block-time window
  ([#10952](https://github.com/ZcashFoundation/zebra/pull/10952)).

## [11.0.0] - 2026-07-17

### Changed

- Major version bump for the rocksdb 0.24 upgrade. `rocksdb::Error` is reachable through
  `ZebraDb`'s public API, so the rocksdb 0.22 → 0.24 bump is a breaking change; 10.1.0
  shipped it without a major and is yanked. Downstream code pinning an older rocksdb must
  upgrade.
- `zebra-chain` dependency bumped to `11.2.0`.
- `zebra-node-services` dependency bumped to `9.1.1`.

### Security

- Checking the remaining transaction value of a block is no longer quadratic in the number of
  transactions (GHSA-4g24-549m-hp75).
- The state service now accepts children of a block that was accepted and has the same
  block header hash (due to [ZIP-244](https://zips.z.cash/zip-0244)) as a block that
  was previously rejected
  ([GHSA-8gxx-hc65-vv82](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-8gxx-hc65-vv82)).

## [10.1.0] - 2026-07-10

### Added

- `CommitCheckpointVerifiedError` re-exported from the crate root
- `CommitCheckpointVerifiedError::inner()` and `CommitSemanticallyVerifiedError::inner()`
  accessors for the underlying `CommitBlockError`
  ([#10916](https://github.com/ZcashFoundation/zebra/pull/10916))

### Changed

- MSRV is now 1.88
- Migrated to `rocksdb 0.24`

## [10.0.0] - 2026-07-02

### Breaking Changes

- The finalized-state open functions now return `Result<_, StateInitError>` instead
  of panicking when a read-only state cannot be opened: `FinalizedState::new`,
  `init_read_only`, `spawn_init_read_only`, and the lower-level `ZebraDb::new`.
  A read-only open against a missing or
  unreadable cache directory, with no existing database on disk, or with an ephemeral
  database also configured (a read-only secondary must not delete the primary's
  files), now returns the new public `StateInitError` rather than panicking. The
  read-write open path is unchanged.
  ([#10741](https://github.com/ZcashFoundation/zebra/pull/10741))
- `ReadRequest::NonFinalizedBlocksListener` is now a struct variant carrying the
  caller's `known_chain_tips`, so the non-finalized blocks listener streams only the
  blocks above the chain tips the caller already has. `NonFinalizedBlocksListener::spawn`
  takes the same `known_chain_tips` set and no longer takes a `Network`.
  `MAX_NON_FINALIZED_CHAIN_FORKS` is now re-exported from the crate root.
- Added `ReadRequest::FindForkPoint { known_blocks }` request and the corresponding
  `ReadResponse::ForkPoint(Option<(block::Height, block::Hash)>)` response. The
  server returns the most recent block in the caller-supplied locator that is
  on the best chain (the fork point) to assist in reorg handling for clients
  that track only a single chain tip at a time.
  ([#10764](https://github.com/ZcashFoundation/zebra/pull/10764)).

### Added

- `request::Spend::Ironwood`
- `impl From<ironwood::Nullifier> for Spend`
- `ReadRequest::IronwoodTree` and `ReadRequest::IronwoodSubtrees { start_index, limit }`, with
  the corresponding `ReadResponse::{IronwoodTree, IronwoodSubtrees}` responses.
- `ValidateContextError::{DuplicateIronwoodNullifier, UnknownIronwoodAnchor}`
- `DiskWriteBatch::{create_ironwood_tree, insert_ironwood_subtree}`
- `ZebraDb`:
  - `contains_ironwood_anchor`
  - `contains_ironwood_nullifier`
  - `ironwood_revealing_tx_loc`
  - `ironwood_subtree_list_by_index_range`
  - `ironwood_tree_by_hash_or_height`
  - `ironwood_tree_by_height`
  - `ironwood_tree_by_height_range`
  - `ironwood_tree_for_tip`
- `impl IntoDisk for ironwood::Nullifier`
- `impl DuplicateNullifierError for ironwood::Nullifier`

### Changed

- Bumped the on-disk database format version (27 → 28) for the Ironwood note
  commitment tree, anchors, subtrees, and nullifier set.
- `IntoDisk for ValueBalance<NonNegative>` now serializes to `[u8; 48]`
  (was `[u8; 40]`), for the added Ironwood pool balance.

### Fixed

- Read-only secondary databases no longer attempt to flush on shutdown, which RocksDB
  rejects and which was logged as an unexpected error
  ([#10784](https://github.com/ZcashFoundation/zebra/pull/10784))
- Finalizing a block no longer re-inserts an emptied side chain into the chain set
  ([#10818](https://github.com/ZcashFoundation/zebra/pull/10818))

## [9.0.1] - 2026-06-18

### Changed

- Increased the local rollback window (`MAX_BLOCK_REORG_HEIGHT`) from 99 to 1000
  blocks as a defence-in-depth measure against sustained consensus splits
  ([#10650](https://github.com/ZcashFoundation/zebra/pull/10650))

## [9.0.0] - 2026-06-10

### Breaking Changes

- Removed `deferred_pool_balance_change` field from `ContextuallyVerifiedBlock`,
  `SemanticallyVerifiedBlock`, and `CheckpointVerifiedBlock`. The deferred pool
  balance change is now calculated on demand and passed as a parameter to
  `FinalizedBlock::from_checkpoint_verified()` and
  `FinalizedBlock::from_contextually_verified()`.
- `CheckpointVerifiedBlock::new()` no longer takes a `deferred_pool_balance_change`
  parameter.

### Fixed

- `QueuedBlocks::dequeue_children()`: fixed `by_height` index handling to remove
  individual hashes instead of the entire height entry, preventing loss of queued
  blocks at the same height
  ([#10604](https://github.com/ZcashFoundation/zebra/pull/10604)).

## [8.0.0] - 2026-06-02

### Changed

- Release for NU6.2 support (updates `zebra-chain` to 9.0.0). Internal refactor of the
  chain-tip mempool-reset height computation; no public API or behavior change.

## [7.0.0] - 2026-05-28

This release fixes four state security issues:

- Drop rejected block hashes from `SentHashes` so honest re-deliveries of a
  block are no longer short-circuited as duplicates
  ([GHSA-4m69-67m6-prqp](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-4m69-67m6-prqp).
- Apply transparent address-balance updates per-transaction in
  debit-before-credit order so same-address self-spend chains do not push
  intermediate balances above `MAX_MONEY` and panic
  ([GHSA-w834-cf6p-9m9w](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-w834-cf6p-9m9w)).
- Pop the matching Sapling/Orchard subtree when popping a non-finalized tip
  that completed one
  ([GHSA-2gf8-q9rr-jq3h](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-2gf8-q9rr-jq3h)).
- Reject repeated shielded transactions cleanly before the defence-in-depth
  `tx_loc_by_hash` assertion
  ([GHSA-hhm7-qrv5-h4r6](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-hhm7-qrv5-h4r6)).

The impact of these issues for crate users will depend on the particular
usage; if you use it as a building block for a consensus node, you should
update.

### Added

- `CommitBlockError::misbehavior_score(&self) -> u32` (currently always `0`;
  mirrors the misbehavior-score API in `zebra-consensus` /
  `zebra-network`).
- `SentHashes::remove(&mut self, hash: &block::Hash)`, used to drop rejected
  block hashes and their tracked outpoints/buffers.

### Changed

- `service::write::BlockWriteSender::spawn` return tuple gained a fourth
  element: an `UnboundedReceiver<block::Hash>` that delivers hashes of
  write-task-rejected non-finalized blocks so the `StateService` can clear
  them from `SentHashes`.
- `zebra-chain` dependency bumped to `8.0.0`.
- `zebra-node-services` dependency bumped to `6.0.0`.

## [6.0.0] - 2026-05-01

### Changed

- `zebra-chain` bumped to `7.0.0`. No direct public-API changes in this crate,
  but consumers of re-exported `zebra-chain` items (e.g. `constants::MIN_TRANSPARENT_COINBASE_MATURITY`)
  inherit that crate's breaking changes.

## [5.0.0] - 2026-03-12

### Breaking Changes

- `zebra-chain` bumped to `6.0.0`
- `Config` added the public field `debug_skip_non_finalized_state_backup_task`
- `NonFinalizedState::with_backup` now takes 5 parameters instead of 4
- Added new variants to public enums:
  - `ReadRequest::IsTransparentOutputSpent`
  - `ReadResponse::IsTransparentOutputSpent`
  - `Request::AnyChainBlock`
  - `ReadRequest::AnyChainBlock`

### Added

- Added `ReadRequest::IsTransparentOutputSpent` and `ReadResponse::IsTransparentOutputSpent` to the read state service
- Added `{ReadRequest, Request}::AnyChainBlock` to the read state service

## [4.0.0] - 2026-02-05

### Breaking Changes

- `zebra-chain` bumped to 5.0.0.
- `CommitSemanticallyVerifiedError` changed from enum to struct.
- `DiskWriteBatch::prepare_*` methods now return `()` or specific error types instead of `Result<(), BoxError>`.
- `FinalizedState::commit_finalized*` methods now return `CommitCheckpointVerifiedError`.

### Added

- `CommitBlockError` enum with `Duplicate`, `ValidateContextError`, `WriteTaskExited` variants.
- `KnownBlock::Finalized` and `KnownBlock::WriteChannel` variants.
- `impl From<ValidateContextError> for CommitSemanticallyVerifiedError`.
- Added the concrete error type `CommitCheckpointVerifiedError` for handling failed state requests during checkpoint verification ([#9979](https://github.com/ZcashFoundation/zebra/pull/9979)) _(documented after release)_
- Added `MappedRequest` for `CommitCheckpointVerifiedBlockRequest` ([#9979](https://github.com/ZcashFoundation/zebra/pull/9979)) _(documented after release)_

## [3.1.2] - 2026-01-21 - Yanked

This should have been a major release, see 4.0.0.

Dependencies updated.

## [3.1.1] - 2025-11-28

No API changes; internal dependencies updated.

## [3.1.0] - 2025-11-17

### Added

- Added `State` and `ReadState` helper traits for convenience when constraining generic type parameters ([#10010](https://github.com/ZcashFoundation/zebra/pull/10010))
- Made `response::NonFinalizedBlocksListener` publicly accessible ([#10083](https://github.com/ZcashFoundation/zebra/pull/10083))

## [3.0.0] - 2025-10-15

This release adds new request and response variants for transaction lookups to support new RPC methods, introduces a configuration option for backing up the non-finalized state, and refactors error handling for improved type safety and clarity.
Additionally, it fixes a regression in Zebra’s sync performance that was introduced when avoiding the use of the RocksDB merge operator.

### Breaking Changes

- Added new configuration field `Config::should_backup_non_finalized_state`
- Added new request and response enum variants:
  - `Request::AnyChainTransaction`
  - `ReadRequest::{AnyChainTransaction, AnyChainTransactionIdsForBlock}`
  - `Response::AnyChainTransaction`
  - `ReadResponse::{AnyChainTransaction, AnyChainTransactionIdsForBlock}`
- Changed `CommitSemanticallyVerifiedError` from a struct to an enum (#9923).
- Removed the `public spawn_init` function.
- Updated error messages in response to failed `CommitSemanticallyVerifiedBlock` state requests ([#9923](https://github.com/ZcashFoundation/zebra/pull/9923))

## Added

- Added `MappedRequest` trait and `CommitSemanticallyVerifiedBlockRequest` for convenient state response and error type conversions ([#9923](https://github.com/ZcashFoundation/zebra/pull/9923))

## Fixed

- Restore initial sync performance by avoiding RocksDB merge operations when the on-disk database format is up-to-date ([#9973](https://github.com/ZcashFoundation/zebra/pull/9973))
- Replaced boxed-string errors in response to failed `CommitSemanticallyVerifiedBlock` and `ReconsiderBlock` state requests with concrete error type ([#9848](https://github.com/ZcashFoundation/zebra/pull/9848), [#9923](https://github.com/ZcashFoundation/zebra/pull/9923), [#9919](https://github.com/ZcashFoundation/zebra/pull/9919))

## [2.0.0] - 2025-08-07

### Breaking Changes

- Renamed `SemanticallyVerifiedBlock::with_deferred_balance()` to
  `with_deferred_pool_balance_change()`
- Renamed `SemanticallyVerifiedBlock::deferred_balance` to
  `SemanticallyVerifiedBlock::deferred_pool_balance_change`

## [1.0.1] - 2025-07-22

### Fixed

- Fix 2.4.0 DB upgrade; add warning if impacted ([#9709](https://github.com/ZcashFoundation/zebra/pull/9709)).
  See the Zebra changelog for more details.

## [1.0.0] - 2025-07-11

First "stable" release. However, be advised that the API may still greatly
change so major version bumps can be common.
