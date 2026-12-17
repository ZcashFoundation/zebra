# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org).

## [20.0.0] - 2026-12-15

### Breaking Changes

- Updated `zcash_primitives` to 0.32.0, `zcash_transparent` to 0.13.0, `zcash_protocol` to 0.12.0 and `zcash_address` to 0.15.0, whose types appear in the public API.

### Added

- Added `shielded_pool::ShieldedPool`, `Transaction::uses_shielded_pool`, and `parameters::ShieldedPoolFreezes` with `ShieldedPoolFreeze` and `FreezeHeightSource`, which hold the heights from which shielded pools are frozen under the draft ZIP "Emergency Freeze of Shielded Pools".
- Added `parameters::ShieldedPoolFreezeHeights`, `parameters::ShieldedPoolFreezeError`, and `ShieldedPoolFreezes::new`, which checks configured shielded pool freeze heights against the heights built into the release and its last checkpoint. Added `Transaction::with_sapling_bundle` for tests, and `Display` for `FreezeHeightSource`.
- Added transparent::CreatedOutput, transparent::created_output, and transparent::created_outputs for indexing legacy and post-quantum transaction outputs.

### Changed

- Added Mainnet NU8 activation at height 3,685,000. Funding queries return an addressless Future Dev and Legal Defense Fund share in place of ZCG from activation through block 6,132,389.
- Documented that a post-quantum (PQ) lookup string is a valid miner address: from NU8, block templates pay its PQ receiver.
- Counted one logical action per 800 post-quantum input bytes instead of 160 in `transaction::zip317::conventional_actions` (and the `conventional_fee` and `unpaid_actions` values derived from it), combining V7 legacy (`T`) and post-quantum (`P`) transparent input bytes before rounding as `ceiling((5 * T + P) / 800)` per [ZIP 273](https://zips.z.cash/zip-0273) and [ZIP 317](https://zips.z.cash/zip-0317) Revision 3 ([zcash/zips#1559](https://github.com/zcash/zips/pull/1559)). A single-key Bonsai spend now counts 10 logical actions (4,000 zatoshis conventional fee) instead of 50 (20,000 zatoshis).

### Fixed

- Rejected non-`SIGHASH_ALL` hash types in `Transaction::sighash` for V7 transactions instead of silently returning the `SIGHASH_ALL` digest ([ZIP 248](https://zips.z.cash/zip-0248)).

### Security

- Fixed `transparent::Address::from_str` taking time quadratic in the length of its input. It now rejects strings longer than the longest valid transparent address without decoding them ([GHSA-7vxv-9632-vrcj](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-7vxv-9632-vrcj)).

## [19.0.0] - 2026-12-11

### Breaking Changes

- Updated `zcash_primitives` to 0.32.0-pre.1, `zcash_transparent` to 0.13.0-pre.1, `zcash_protocol` to 0.12.0-pre.1 and `zcash_address` to 0.15.0-pre.1, whose types appear in the public API.

### Changed

- Updated `transaction::zip317::conventional_actions` (and the `conventional_fee` and `unpaid_actions` values derived from it) for [ZIP 317](https://zips.z.cash/zip-0317) Revision 3 ([zcash/zips#1553](https://github.com/zcash/zips/pull/1553)): from NU8 activation, the standard P2PKH input size rises from 150 to 160 bytes for transactions of every version, and each legacy transparent input of a V7 transaction ([ZIP 248](https://zips.z.cash/zip-0248)) counts its 2-byte `TransparentSighashInfo`. A single-key Bonsai spend ([ZIP 273](https://zips.z.cash/zip-0273)) now counts 50 logical actions instead of 53.

### Fixed

- Fixed `Transaction::auth_digest` and `Transaction::unmined_id` for V7 transactions with transparent or post-quantum inputs: their transparent authorizing data is now hashed under the `ZTxAuthTransH_v7` personalization, as [ZIP 248](https://zips.z.cash/zip-0248) now specifies, so their `WtxId` and the authorizing data root of their block change. Transaction IDs and signature hashes do not change.

## [18.0.0] - 2026-12-10

### Breaking Changes

- Updated `zcash_primitives` to 0.32.0-pre.0, `zcash_transparent` to 0.13.0-pre.0, `zcash_protocol` to 0.12.0-pre.0, `zcash_address` to 0.15.0-pre.0, `zcash_script` to 0.7.0-pre.0, `orchard` to 0.17.0-pre.0 and `sapling-crypto` to 0.10.0-pre.0, whose types appear in the public API. `zcash_transparent`'s `bundle::TxOut` takes its value type as a parameter, so a `transparent::Output` converts to a `TxOut<zcash_protocol::value::Zatoshis>`.
- Added the `CoinbaseSubsidyMismatch`, `CoinbaseLockboxDepositsMismatch` and `CoinbaseFeesMismatch` variants to `parameters::subsidy::SubsidyError`, which is not `#[non_exhaustive]`, so exhaustive matches on it need arms for them. They are for a V7 coinbase transaction ([ZIP 248](https://zips.z.cash/zip-0248)). `subsidy::subsidy_is_valid` returns the first one when the coinbase bundle states a block subsidy that is not the expected one, and the second one when its lockbox deposits are not the values of the block's funding streams to the deferred pool. `subsidy::miner_fees_are_valid` returns the third one when the coinbase transaction's fee entry is not the total fees of the block's other transactions. Coinbase transactions of earlier versions state none of these values, and are checked as before.
- `transparent::Utxo` has a new public field, `pq_lock`, which is `None` for a legacy coin and holds the lock of a post-quantum (PQ) coin. Code that builds a `Utxo` with a struct literal must use `Utxo::new` or `Utxo::new_pq` instead. A V7 transaction numbers its PQ outputs after its legacy outputs, so `new_transaction_ordered_outputs` returns PQ coins at the indexes that follow the legacy outputs. `Transaction::spent_outpoints`, `has_transparent_inputs`, `has_transparent_outputs`, `lock_time`, `coinbase_spend_restriction`, `value_balance` and `transparent_value_balance_from_outputs` count PQ inputs and outputs as transparent ones.
- `transaction::SigHasher::new`, `Transaction::sighash` and `Transaction::sighasher` take the outpoints and post-quantum (PQ) coins that the PQ inputs of a transaction spend, in PQ input order, and return an error if an outpoint is not the one its PQ input names. Every V7 signature hash commits to them ([ZIP 248](https://zips.z.cash/zip-0248)), and these functions return an error for a V7 transaction without one coin for each PQ input. Added `SigHasher::v7_pq_input_sighash`, which returns the signature hash of a PQ input.
- Added the Future Dev and Legal Defense Fund (FDLDF) lockbox to `value_balance::ValueBalance` and issued supply. Its canonical byte array is now 64 bytes, and `ValueBalanceError` has a new `Fdldf` variant, so exhaustive matches on it need an arm for it.
- Added `parameters::subsidy::FundingStreamReceiver::FutureDevAndLegalDefenseFund` for addressless funding streams in configured schedules. Update exhaustive receiver matches to handle the new lockbox.
- Credited scheduled FDLDF deposits in `Block::chain_value_pool_change`, which returns the new `ValueBalanceError::BlockSubsidy` if it can't calculate the block subsidy. Exhaustive matches on `ValueBalanceError` need an arm for it.

### Added

- Added V7 transactions ([ZIP 248](https://zips.z.cash/zip-0248)): `Transaction` deserializes and serializes them, and `Transaction::version` returns 7. Their transparent bundle has the post-quantum input and output lists of [ZIP 273](https://zips.z.cash/zip-0273), which `Transaction::has_pq_transparent_data` reports and `Transaction::inputs` and `Transaction::outputs` leave out. They need the NU8 consensus branch ID.
- Added the signature hashes of V7 transactions ([ZIP 248](https://zips.z.cash/zip-0248)): `SigHasher::sighash` returns the hash of a transparent input, and the new `SigHasher::v7_sapling_sighashes`, `v7_orchard_sighashes` and `v7_ironwood_sighashes` return the hash of each Sapling spend or action and of the binding signature. `SigHasher::sighash` panics if it is asked for a shielded sighash of a V7 transaction, which has no shared one. With the `proptest-impl` feature, `Transaction::signed_transparent_v7` builds and signs a V7 transaction.
- Added `Transaction::coinbase_height`, the block height that a coinbase transaction states. A V7 coinbase transaction ([ZIP 248](https://zips.z.cash/zip-0248)) states it in its coinbase bundle, because it has no transparent input, so `Block::coinbase_height` now also returns the height of a block whose first transaction is a V7 coinbase, and `None` if that height is above `Height::MAX`. Added `transaction::MIN_TX_SIZE`, the size of the smallest transaction that can be valid in a block, which is the 53 bytes of the smallest V7 coinbase. A block's transactions fail to deserialize when they average less than `MIN_TX_SIZE`, and `Transaction::max_allocation` is the block size limit divided by it. With the `proptest-impl` feature, `Transaction::v7_coinbase` builds a V7 coinbase transaction from a `transaction::V7Coinbase`, and `Transaction::smallest_v7_coinbase` returns the smallest one.
- Added the `transparent::pq_address` module, which parses and encodes post-quantum lookup strings: [ZIP 316](https://zips.z.cash/zip-0316) Revision 2 `tu` Unified Addresses whose only data item is one post-quantum P2SH receiver. `parse` returns the scheme byte, the commitment and the canonical lookup string of the receiver, and `encode` returns the canonical lookup string.
- Added the `transparent::PqLock`, `PqOutput` and `PqInput` types for the post-quantum (PQ) transparent inputs and outputs of V7 transactions, with `Transaction::pq_inputs` and `Transaction::pq_outputs`, and `Transaction::pq_spent_outpoints`, `Transaction::pq_unlock_scripts` and `Transaction::pq_output_count`, which read the PQ inputs and outputs without copying their scripts. Added `transparent::pq_commitment`, which returns the format 0 commitment to a spending script ([ZIP 273](https://zips.z.cash/zip-0273)), `PqLock::is_defined`, and `transparent::UnsupportedPqFormat`, the error converting a PQ output in a format that transactions can't encode. Added `Utxo::new_pq`, `Utxo::is_pq`, `Utxo::pq_output`, `OrderedUtxo::new_pq`, `transparent::created_utxo` and `transparent::PQ_COIN_LEGACY_SCRIPT`. With the `proptest-impl` feature, `Transaction::test_v7` builds a V7 transaction with PQ entries, `Transaction::test_v7_coinbase_with_pq_outputs` builds a V7 coinbase transaction that pays PQ outputs, and `Arbitrary for Utxo` samples PQ coins.
- Added `SigHasher::v7_pq_input_sighash`, which returns the sighash of a post-quantum (PQ) input: the message that each of its Bonsai signatures signs, with the context `ZcashT` ([ZIP 273](https://zips.z.cash/zip-0273)). With the `proptest-impl` feature, `transaction::PqSigningKey` signs PQ inputs with a Bonsai key, and the `transaction::test_signing_pq` module builds their unlock scripts.
- With the `proptest-impl` feature, `TransparentSigningKey::p2pkh_unlock_script` signs a legacy input of a transaction that `Transaction::signed_transparent` cannot build, such as a V7 transaction with post-quantum inputs.
- Added `parameters::subsidy::v7_lockbox_deposits`, the lockbox deposits that a V7 coinbase transaction must state.
- Added `transparent::pq_address::PqLookup::lock`, which returns the post-quantum lock that a lookup string names, or `None` if consensus rules do not define its scheme; `transparent::pq_address::encode_lock`, which encodes the canonical lookup string of a lock; and `transparent::pq_address::has_lookup_prefix`, which recognizes the `tu1`, `tutest1` and `turegtest1` prefixes.
- Included the FDLDF funding stream in coinbase subsidy and miner-fee checks on networks that configure it.
- Exposed subsidy::lockbox_id for looking up the ZIP 248 identifier of a funding stream receiver.

### Changed

- `Transaction::sighash`, `Transaction::sighasher` and `transaction::SigHasher::new` return `Error::Conversion` for a V5 or later transaction with transparent inputs when the number of previous outputs differs from the number of inputs. They used to return a hasher for the outputs they were given.
- A V4 transaction with a non-zero `valueBalanceSapling` and no Sapling spends or outputs fails to deserialize with `SerializationError::Io`, the error `zcash_primitives` returns for it, instead of `SerializationError::BadTransactionBalance`.
- V5 and V6 transactions with the NU8 consensus branch ID now deserialize. They are only valid in blocks from the NU8 activation height.
- `miner_fees_are_valid` counts the post-quantum (PQ) outputs of a coinbase transaction as transparent outputs. `Transaction::is_valid_non_coinbase` returns `false` for a transaction with a PQ input that spends the null outpoint ([ZIP 248](https://zips.z.cash/zip-0248)). `VerifiedUnminedTx::p2sh_sigop_count` includes the signature checks of PQ inputs.
- `transaction::zip317::conventional_actions`, and the conventional fee that it sets, counts the post-quantum (PQ) inputs and outputs of a V7 transaction as transparent inputs and outputs. A PQ input counts its outpoint, sequence number, 2-byte `TransparentSighashInfo` and length-prefixed input script, and a PQ output counts 42 bytes. A single-key Bonsai spend counts 53 logical actions.
- Raised the MSRV to 1.91.
- Counted the value that a V7 transaction removes from circulation ([ZIP 233](https://zips.z.cash/zip-0233)): `Transaction::value_balance` and `ValueBalance::remaining_transaction_value` include its ZIP 233 value pool delta, so removed value is not a miner fee, and `Block::chain_value_pool_change` adds the block's removals to the NSM balance. `subsidy::miner_fees_are_valid` counts a V7 coinbase transaction's ZIP 233 amount in its total output value. Added `Transaction::nsm_value_balance`, `Transaction::zip233_amount` and `ValueBalance::from_nsm_amount`. With the `proptest-impl` feature, `Transaction::signed_transparent_v7_with_zip233` builds and signs a V7 transaction that removes value from circulation, and `V7Coinbase::build_transparent_with_zip233` builds a V7 coinbase transaction with only transparent outputs that does.
- Scheduled NU8 at height 4,726,000 in the default Testnet parameters. From this block, consensus and transaction signing use branch ID `0x42e13092`.
- Converting a Unified Address with a post-quantum (PQ) P2SH receiver ([ZIP 273](https://zips.z.cash/zip-0273)) to `primitives::Address` skips the PQ receiver instead of failing, so a PQ-only address converts to an `Address::Unified` without receivers.

## [17.0.0] - 2026-12-07

### Breaking Changes

- Added `parameters::NetworkUpgrade::Nu8`, with consensus branch ID `0x42e13092`, and `parameters::testnet::ConfiguredActivationHeights::nu8` (the `NU8` activation height key). NU8 has no Mainnet or default Testnet activation height yet.

### Added

- Added `SerializedBlock::into_bytes` and `SerializedTransaction::into_bytes` to unwrap serialized bytes without copying.
- Added the `parameters::test_networks` module behind the `proptest-impl` feature, with `public()`, `all_kinds()`, and `with_activations()` helpers for tests that cover several networks.
- Added `Network::local_initial_peers_only`, `Network::broadcast_to_all_peers`, `Network::always_close_to_tip`, and `Network::sync_restart_delay`, with matching `testnet::Parameters` getters, which describe the peer and sync policies that Regtest previously applied through `is_regtest()` checks.

### Changed

- Made `futures` an optional dependency, enabled by the `async-error` and `proptest-impl` features, since only code behind those features uses it.

### Fixed

- `transparent::Address::script()` now returns the P2PKH script for TEX addresses, as ZIP 320 specifies, instead of an empty script ([#11892](https://github.com/ZcashFoundation/zebra/issues/11892)).

## [16.1.0] - 2026-12-01

### Added

- `sapling::tree::NoteCommitmentTree::append_batch` and `orchard::tree::NoteCommitmentTree::append_batch` append a block of note commitments at once, reducing aligned subtrees in parallel.
- Added `Block::zcash_deserialize_parallel`, which decodes large blocks' transactions in parallel, one block at a time, and limits the work spent past an invalid transaction to about the size of the valid prefix.
- Added `ChainTip::best_tip_changed_at`, which returns when the current best tip was published if its hash matches, with a default implementation that returns `None`.

### Changed

- Orchard Merkle node hashing reuses one Sinsemilla hash domain, and `NoteCommitmentTrees::update_trees_parallel` appends each block's commitments as a batch.
- Lowered `transaction::zip317::MARGINAL_FEE` from 1,000 to 400 zatoshis per logical action, which `conventional_fee()` and `unpaid_actions()` follow, and `transaction::zip317::MEMPOOL_TX_FEE_REQUIREMENT_CAP` from 1,000 to 800 zatoshis, so that the size-based minimum fee in `mempool_checks()` never rejects a transaction that pays its conventional fee.
- Documented that `VerifiedUnminedTx::height` must be the tip height that the mempool verified a transaction at, because the block verifier in `zebra-consensus` reuses the mempool's verification of a transaction based on it.
- Updated `equihash` to 0.3.1 and enabled its `unsafe-verifier` feature, so `Solution::check` uses AVX2 or NEON instructions when the CPU has them. The `internal-miner` feature now also enables `equihash/unsafe-solver`, which speeds up `Solution::solve`.
- Updated `zcash_primitives` to 0.31.1 and `zcash_transparent` to 0.11.1, which read and write Orchard proofs and transparent scripts in bulk when a `Transaction` is parsed or serialized.
- Updated `sinsemilla` to 0.2.1, which hashes Orchard Merkle nodes with precomputed lookup tables and batch evaluation. The tables are built on first use and take about 3.3 MiB, or 4 MiB on macOS. Setting `SINSEMILLA_TABLE_LIMIT` at build time can only make them larger.
- Raised the minimum version of `halo2_proofs` to 0.4.2.

### Fixed

- `founders_reward` no longer panics on a configured Testnet whose slow-start subsidy is not a multiple of 5. It now uses truncating integer division, matching zcashd (`GetBlockSubsidy(nHeight) / 5`). Mainnet and the public Testnet are unchanged. Fixes [#11792](https://github.com/ZcashFoundation/zebra/issues/11792).

## [16.0.0] - 2026-11-16

### Breaking Changes

- Removed unused Orchard construction APIs: `orchard::NoteCommitment`, `error::NoteError`, `orchard::ValueCommitment::{new, randomized}`, `orchard::ShieldedData::binding_verification_key`, and conversions from `orchard::Diversifier` to Pallas points ([#11488](https://github.com/ZcashFoundation/zebra/pull/11488)).
- `Transaction::value_balance`, `Block::chain_value_pool_change`, `Block::chain_value_pool_change_and_fees`, `Block::transaction_fees` and `transparent::Input::value` take any `HashMap<OutPoint, U>` with `U: AsRef<transparent::Utxo>`, so ordered UTXO maps no longer need to be copied; `transparent::Input::value_from_ordered_utxos` is removed in favour of `Input::value`. Callers passing an empty map may need a type annotation.
- Added `parameters::network::error::ParametersBuilderError::MissingBranchId`. `ParametersBuilder::with_activation_heights` now returns it when a configured network upgrade from Overwinter on has no consensus branch ID in this build, so `zebrad` stops at config load instead of panicking in the history tree at that upgrade's activation block ([#11482](https://github.com/ZcashFoundation/zebra/issues/11482)).
- Remove the `elasticsearch` feature. The `serde::Serialize` impls it enabled on `Block`, `Transaction` and transparent types are still available with `proptest-impl`.

### Added

- `impl AsRef<transparent::Utxo> for transparent::Utxo`.

### Changed

- Reduce large block transaction-ID and authorizing-data Merkle tree levels in parallel without changing their roots or public APIs.
- Generate matching NU5 coinbase expiry heights in partial test chains.
- Reduce direct build dependencies by using standard-library assertions and ceiling division.

### Fixed

- Display TEX addresses as Bech32m with the `tex`, `textest` or `texregtest` HRP (ZIP 320). `transparent::Address` previously printed and serialized them as the P2PKH address with the same key hash.

### Security

- `Block` deserialization rejects some malformed blocks earlier, before reading all of their transactions.

## [15.0.0] - 2026-10-22

### Breaking Changes

- Updated `zcash_primitives` to 0.31.0, `zcash_address` to 0.14.0, `zcash_transparent` to 0.11.0, `zcash_protocol` to 0.11.0 and `zcash_history` to 0.6.0, whose `V1`, `V2` and `V3` are re-exported from `primitives::zcash_history`. Their types appear in the public API ([#11614](https://github.com/ZcashFoundation/zebra/pull/11614), [#11784](https://github.com/ZcashFoundation/zebra/pull/11784), [#11877](https://github.com/ZcashFoundation/zebra/pull/11877)).

### Added

- Parse Regtest TEX addresses, which use the `texregtest` HRP. `transparent::Address::from_str` previously accepted only the Mainnet and Testnet HRPs, so Regtest TEX addresses were rejected as unparsable.
- Added the NU7 Mainnet activation height, `parameters::constants::activation_heights::mainnet::NU7` (3,543,405).

### Changed

- Raised the MSRV to 1.89.

### Fixed

- With the `proptest-impl` feature, `Transaction::with_transparent_inputs` no longer leaves an empty transparent bundle when a transaction ends up with no transparent inputs or outputs. An empty bundle hashes differently from an absent one but serializes to the same bytes, which parse as absent, so the txid of a v5 or v6 transaction did not match its serialized form, including in transactions from `fix_generated_transaction` and `Block::partial_chain_strategy`.
- `Transaction::has_transparent_inputs()` and `has_transparent_outputs()` now read the transparent bundle's lengths instead of rebuilding and converting the whole input or output vector, and `coinbase_spend_restriction()` uses the non-allocating check.
- Blocks generated with valid commitments by the `proptest-impl` strategies now have a merkle root that matches their transactions.

### Security

- Bound the upfront `Vec` reservation in `zcash_deserialize_bytes_external_count` (and therefore `zcash_deserialize_string_external_count`, which delegates to it) so a peer-supplied byte count cannot force a large allocation before any payload byte is read. The buffer now grows incrementally as real bytes arrive, mirroring the element-path cap added in PR #10563. CWE-770 ([#10572](https://github.com/ZcashFoundation/zebra/issues/10572)).
- Compute transaction signature hashes from digests cached once per transaction, so verifying a transaction's transparent inputs is linear in their number instead of quadratic. Previously, a single 2 MB transaction with tens of thousands of stub-signed inputs could keep a node's CPU busy for minutes ([GHSA-j4cw-58mj-7w6v](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-j4cw-58mj-7w6v)).

## [14.0.0] - 2026-10-01

### Breaking Changes

- `parameters::subsidy::{scheduled_block_subsidy, block_subsidy_with_parent_pools}` expose scheduled and parent-dependent subsidies. Adds NSM issuance, including `ValueBalance::{nsm_amount, set_nsm_amount}`. Update `parameters::testnet::RegtestParameters` literals for the new `initial_nsm_value_balance` and `nsm_reissuance_height` fields. The explicit initial reserve is credited at NU7 activation and excluded from issued supply. Omitting the reissuance height derives ZIP 237's scheduled-issuance crossover; short custom schedules may have none. `parameters::testnet::Parameters::configured_nsm_reissuance_height` returns only the explicit setting, unlike the effective `nsm_reissuance_height` accessor on `parameters::{Network, testnet::Parameters}`. Use `parameters::testnet::ParametersBuilder::with_nsm_reissuance_height` for explicit overrides and `parameters::subsidy::nsm_reissuance_is_active` to check activation. From the NSM reissuance height, context-free `parameters::subsidy::block_subsidy` returns `SubsidyError::ParentChainValuePoolsRequired`; use the parent-aware API for the total subsidy. Update exhaustive matches for `parameters::subsidy::SubsidyError::{Other, ParentChainValuePoolsRequired}` and `value_balance::ValueBalanceError::Nsm` ([#11454](https://github.com/ZcashFoundation/zebra/pull/11454), [#11530](https://github.com/ZcashFoundation/zebra/pull/11530)).
- [ZIP 218](https://zips.z.cash/zip-0218) parameters for NU7: a 25-second target block spacing, a 102-block difficulty averaging window, a 5,040,000-block halving interval, and a block subsidy divided by a further factor of 3, so issuance per unit of wall clock time is unchanged. Implementers of `parameters::subsidy::ParameterSubsidy` must provide `post_nu7_halving_interval()` and `nu7_activation_height() -> Option<Height>`. `NetworkUpgrade::averaging_window()` and `averaging_window_for_height()` replace the `POW_AVERAGING_WINDOW` constant for consensus checks. Adds `parameters::{POST_NU7_POW_TARGET_SPACING, NU7_POW_TARGET_SPACING_RATIO, POST_NU7_POW_AVERAGING_WINDOW, MAX_POW_AVERAGING_WINDOW}`. ([#11529](https://github.com/ZcashFoundation/zebra/pull/11529))
- `Block::chain_value_pool_change` now requires the network and parent chain value pools. `Block::chain_value_pool_change_and_fees` returns the same accounting delta and optional aggregate fees in one traversal; neither method validates the coinbase payout. `ValueBalance` serialization uses a fixed 56-byte representation including the NSM balance, even when zero. `transparent::utxos_from_ordered_utxos` accepts an iterator of owned entries, avoiding an intermediate map ([#11530](https://github.com/ZcashFoundation/zebra/pull/11530)).
- `parameters::testnet::ParametersBuilder::extend_funding_streams` returns `Result<Self, ParametersBuilderError>` instead of `Self`. Builder validation rejects unsupported halving schedules, issuance above the monetary cap, zero configured funding address periods, and insufficient recipient addresses. `to_network` returns an error rather than panicking on address shortages; explicitly extend addresses when required. `with_halving_interval` requires an interval in `1..=Height::MAX` and the first halving must be representable. ([#11529](https://github.com/ZcashFoundation/zebra/pull/11529))
- `chain_tip::ChainTip::is_at_or_near_network_tip` now accepts the current `chrono::DateTime<Utc>` instead of a network reference and compares the tip age. Replace `chain_tip::AT_OR_NEAR_TIP_THRESHOLD` with `chain_tip::AT_OR_NEAR_TIP_MAX_AGE`, a `chrono::Duration`, to preserve the freshness allowance across NU7 ([#11529](https://github.com/ZcashFoundation/zebra/pull/11529)).
- `parameters::subsidy::funding_stream_address_period` now returns signed `HeightDiff` and floors negative periods; subtract periods before converting to an unsigned funding-address index. ZIP 207 triples the remaining partial address period at NU7, then uses 105,000-block periods on the public schedule. Canonical ZIP 214 revision-2 streams active at NU7 end at the adjusted third halving; expired streams are not reactivated and explicit custom ranges are preserved. ([#11529](https://github.com/ZcashFoundation/zebra/pull/11529))
- Exclude unspendable genesis transparent outputs from chain value-pool accounting. Existing custom-network state with nonzero genesis outputs must be rebuilt; public-network genesis outputs are zero and their issued balances are unchanged ([#11530](https://github.com/ZcashFoundation/zebra/pull/11530)).
- `parameters::subsidy::{MAINNET_INITIAL_NSM_VALUE_BALANCE, TESTNET_INITIAL_NSM_VALUE_BALANCE}` specify the historical public reserve seeds: 36,858,445,520 and 55,768,414,957 zatoshis. Testnets using public Testnet magic inherit its seed when omitted, regardless of network name or checkpoints; other Testnets and Regtest default to zero. `parameters::testnet::Parameters::configured_initial_nsm_value_balance` returns only the explicit setting ([#11530](https://github.com/ZcashFoundation/zebra/pull/11530)).
- `parameters::testnet::{ParametersBuilder::to_network, Parameters::new_regtest}` reject overlapping nonempty funding-stream height ranges after inherited NU7 defaults are applied. Update custom parameters to use disjoint ranges; adjacent and empty ranges are accepted, including empty recipient lists when automatically extending an empty range ([#11554](https://github.com/ZcashFoundation/zebra/pull/11554)).
- `parameters::testnet::{ParametersBuilder::to_network, Parameters::new_regtest}` reject TEX addresses for non-deferred funding-stream recipients. Configure P2SH or P2PKH recipients instead ([#11554](https://github.com/ZcashFoundation/zebra/pull/11554)).
- Updated `zcash_primitives` to 0.31.0-pre.0, `zcash_protocol` to 0.11.0-pre.0, `zcash_address` to 0.14.0-pre.0 and `zcash_transparent` to 0.11.0-pre.0 for NU7, along with `orchard` 0.16, `sapling-crypto` 0.9, `halo2_proofs` 0.4, `reddsa` 0.6, `redjubjub` 0.9, `jubjub` 0.11, `incrementalmerkletree` 0.9, `zcash_note_encryption` 0.5, `zcash_script` 0.6 and `secp256k1` 0.33. Their types appear in the public API, including the `primitives::{reddsa, redjubjub}` and `transaction::TxVersion` re-exports, `Transaction::orchard_flags`, and the `transaction::compat` conversions ([#11559](https://github.com/ZcashFoundation/zebra/pull/11559)).
- Updated `ed25519-zebra` to 5.0.0, `x25519-dalek` to 3 and `rand_core` to 0.10. The first two are re-exported as `primitives::{ed25519, x25519}`, and `orchard::Diversifier::new`, `orchard::Note::new`, `orchard::ValueCommitment::randomized` and `sapling::Diversifier::new` now take a `rand_core` 0.10 `Rng + CryptoRng` ([#11559](https://github.com/ZcashFoundation/zebra/pull/11559)).

### Added

- `parameters::subsidy::{subsidy_is_valid, miner_fees_are_valid, funding_stream_address}` and `CoinbaseTransactionError`, moved from `zebra-consensus` so that contextual validation can use them ([#11454](https://github.com/ZcashFoundation/zebra/pull/11454)).
- `Block::transaction_fees` and `parameters::subsidy::{nsm_value_balance_is_tracked, nsm_fee_contribution}` support NU7 fee accounting. From NU7 activation, the NSM receives 60% of aggregate block transaction fees, rounded down, and `miner_fees_are_valid` excludes that contribution from the miner payout ([#11487](https://github.com/ZcashFoundation/zebra/pull/11487), [#11530](https://github.com/ZcashFoundation/zebra/pull/11530)).
- `parameters::subsidy::cumulative_scheduled_issuance` sums the scheduled subsidy across slow start, spacing upgrades and halvings, including the scheduled genesis subsidy ([#11529](https://github.com/ZcashFoundation/zebra/pull/11529)).
- `parameters::Network::directory_name`: a persistent storage namespace that includes configured Testnet wire magic. ([#11527](https://github.com/ZcashFoundation/zebra/pull/11527))
- `NetworkUpgrade::duration_between_heights`, the target block time between two heights with each block charged the target spacing at its own height ([#11483](https://github.com/ZcashFoundation/zebra/issues/11483)).

### Changed

- Use the [ZIP 259](https://zips.z.cash/zip-0259) NU7 consensus branch ID `0x77190AD9` for v5 and v6 transactions instead of placeholder branch IDs. ([#11527](https://github.com/ZcashFoundation/zebra/pull/11527))
- `parameters::subsidy::height_for_halving` applies the slow-start shift once before Blossom and NU7 spacing changes, including when the first halving precedes Blossom ([#11529](https://github.com/ZcashFoundation/zebra/pull/11529)).
- `parameters::subsidy::subsidy_is_valid` requires fixed lockbox disbursements even when the total block subsidy is zero, without requiring zero-valued proportional funding outputs ([#11530](https://github.com/ZcashFoundation/zebra/pull/11530)).
- `parameters::testnet::ParametersBuilder::is_compatible_with_default_parameters` includes the temporary Orchard-disabling height in public Testnet compatibility checks ([#11527](https://github.com/ZcashFoundation/zebra/pull/11527)).
- Chain-tip height estimates use the candidate block spacing across upgrade boundaries in both directions and floor negative fractional time offsets ([#11529](https://github.com/ZcashFoundation/zebra/pull/11529)).
- `parameters::testnet::ParametersBuilder::with_activation_heights` rejects out-of-order explicit upgrades before coalescing equal heights, preventing a later upgrade from hiding an invalid earlier activation ([#11527](https://github.com/ZcashFoundation/zebra/pull/11527)).
- Converting an activation map into `parameters::testnet::ConfiguredActivationHeights` preserves implicit upgrades at shared heights. This prevents `Parameters::new_regtest` from assigning earlier default heights when a configured Regtest is serialized and loaded again ([#11527](https://github.com/ZcashFoundation/zebra/pull/11527)).
- `parameters::testnet::ParametersBuilder::with_network_name` rejects reserved network names case-insensitively. ([#11527](https://github.com/ZcashFoundation/zebra/pull/11527))
- [ZIP 2008](https://zips.z.cash/zip-2008) rotates the Mainnet FPF recipient from `t3cFfPt1Bcvgez9ZbMBFWeZsskxTkPzGCow` to the P2PKH address `t1MkHnkxVjNpNbCrSs3AJ8J7ZSp6NTYiUcG` at the first address period after the period containing the last pre-NU7 block. Funding-output validation accepts the assigned P2PKH recipient. Mainnet NU7 activation remains unassigned. ([#11527](https://github.com/ZcashFoundation/zebra/pull/11527))
- `parameters::constants::activation_heights::testnet::NU7` exposes the assigned height 4,465,026, and `parameters::Network::new_default_testnet` activates NU7 there. The adjusted third halving is at 4,497,948, and [ZIP 237](https://zips.z.cash/zip-0237) derives the first NSM reissuance height as 7,305,222. Mainnet NU7 activation remains unassigned ([#11554](https://github.com/ZcashFoundation/zebra/pull/11554)).

## [13.0.1] - 2026-09-25

### Security

- Reject malformed V6 transactions during deserialization to prevent a remotely triggerable denial of service ([GHSA-h5rr-8pqv-grp9](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-h5rr-8pqv-grp9)).

## [13.0.0] - 2026-09-23

### Breaking Changes

- `transaction::Transaction` is now a newtype wrapping `zcash_primitives::transaction::Transaction`, rather than an enum of Zebra-owned structs. Its variants and their fields are no longer public: use the accessor methods, and the `Transaction::test_v*` constructors under the `proptest-impl` feature to build transactions in tests ([#10461](https://github.com/ZcashFoundation/zebra/pull/10461)).
- Transaction and block accessors that returned references to shielded data now return owned values, because that data is owned by `zcash_primitives`. Callers no longer need `.cloned()` ([#10461](https://github.com/ZcashFoundation/zebra/pull/10461)).
- Transaction serialization is delegated to `zcash_primitives`. The `ZcashSerialize` and `ZcashDeserialize` impls for Zebra's own `sapling`, `orchard` and `ironwood` shielded-data types are now compiled only for tests, so they are no longer part of the released API ([#10461](https://github.com/ZcashFoundation/zebra/pull/10461)).
- Removed `transaction::txid::TxIdBuilder` and the `transaction::builder` module. Transaction IDs and coinbase construction now come from `zcash_primitives` ([#10461](https://github.com/ZcashFoundation/zebra/pull/10461)).

### Added

- `transaction::Transaction::ironwood_anchor`, `has_enough_ironwood_flags`, `orchard_proof_size_is_canonical` and `ironwood_proof_size_is_canonical` ([#10461](https://github.com/ZcashFoundation/zebra/pull/10461)).
- `transaction::sprout_joinsplit_key_proof_and_ciphertexts`, which reads the `ephemeralKey`, zero-knowledge proof, and `encCiphertexts` of a Sprout JoinSplit. `zcash_primitives` does not expose accessors for those fields, and only exposes the proof for the Groth16 (V4) variant, not PHGR13 (V2/V3) ([#10461](https://github.com/ZcashFoundation/zebra/pull/10461), [#11415](https://github.com/ZcashFoundation/zebra/pull/11415)).
- With the `proptest-impl` feature: `transaction::arbitrary::shielded`, which builds Orchard and Ironwood bundles for tests, and `Transaction::test_v6`, `test_v5_with_orchard` and `test_v6_with_bundles` ([#10461](https://github.com/ZcashFoundation/zebra/pull/10461)).

### Changed

- `transaction::zip317::MARGINAL_FEE` is now 1000 zatoshis per logical action instead of 5000, per [zcash/zips#1352](https://github.com/zcash/zips/pull/1352); `conventional_fee()` and `unpaid_actions()` follow it ([#11290](https://github.com/ZcashFoundation/zebra/pull/11290)).

## [12.0.0] - 2026-08-10

### Breaking Changes

- Added the `ValueBalanceError::Total` variant returned when the sum of value
  pools is out of range
  ([#10817](https://github.com/ZcashFoundation/zebra/pull/10817)).

### Added

- `ValueBalance::total`, which returns the sum of all value pool balances
  ([#10817](https://github.com/ZcashFoundation/zebra/pull/10817)).

## [11.3.0] - 2026-07-27

### Added

- `ironwood::ShieldedData::data_mut`
- With the `proptest-impl` feature:
  - `transaction::Transaction::v6_strategy`
  - `impl Arbitrary for orchard::ShieldedDataV6` and `ironwood::ShieldedData`
  - `parameters::NetworkUpgrade::nu6_3_branch_id_strategy`
  - `transaction::Transaction::ironwood_value_balance_mut`

### Changed

- `AT_OR_NEAR_TIP_THRESHOLD` is now 1,000 blocks, keeping peer stall detection disabled during
  long gaps between blocks ([#11122](https://github.com/ZcashFoundation/zebra/pull/11122)).
- Updated `zcash_primitives` and `zcash_proofs` to 0.30, `zcash_keys` to 0.16, and
  `zcash_transparent` to 0.10
  ([#11111](https://github.com/ZcashFoundation/zebra/pull/11111)).

### Fixed

- With the `proptest-impl` feature, the arbitrary `Transaction` strategy now generates v6
  transactions (with v6 Orchard and Ironwood bundles) for NU6.3 and later network upgrades,
  and accepts a transaction version override of 6. Previously it only generated v4/v5
  transactions for those upgrades, so property tests built on it could never observe
  v6/Ironwood data ([#11075](https://github.com/ZcashFoundation/zebra/pull/11075)).

## [11.2.0] - 2026-07-17

### Added

- `block::Header::{SERIALIZED_SIZE, REGTEST_SERIALIZED_SIZE, serialized_size}`
- `transaction::zip317::MARGINAL_FEE`
- `work::equihash::Solution::{SERIALIZED_SIZE, REGTEST_SERIALIZED_SIZE, serialized_size}`

### Security

- Computing `transaction::Transaction::value_balance` no longer clones the entire UTXO map per
  call (GHSA-4g24-549m-hp75).

## [11.1.0] - 2026-07-10

### Added

- NU6.3 (Ironwood) now activates on Mainnet at height 3,428,143, matching `zcash_protocol`
- `AT_OR_NEAR_TIP_THRESHOLD` constant and `ChainTip::is_at_or_near_network_tip()`
  method for determining whether the node is within 5 blocks of the estimated network tip
  ([#10732](https://github.com/ZcashFoundation/zebra/pull/10732))

### Changed

- MSRV is now 1.88
- Updated `zcash_protocol`, `zcash_primitives`, `zcash_keys`, `zcash_address`,
  `zcash_transparent`, `zcash_proofs`, `zcash_history`, and `orchard` to their released
  NU6.3 versions

## [11.0.0] - 2026-07-02

### Added

- `parameters::NetworkUpgrade::Nu6_3`
- `parameters::constants::activation_heights::testnet::NU6_3`
- `parameters::testnet::ConfiguredActivationHeights::nu6_3`
- `parameters::testnet::RegtestParameters::should_allow_unshielded_coinbase_spends`:
  optional override for whether Regtest allows coinbase outputs to be spent into
  transparent outputs. Defaults to allowing them, and does not affect
  `Network::is_regtest()`.
- `ironwood` module
- `impl {ZcashSerialize, ZcashDeserialize} for Option<ironwood::ShieldedData>`
- `impl From<ironwood::Nullifier> for [u8; 32]`
- `orchard::shielded_data::Flags::ENABLE_CROSS_ADDRESS`
- `orchard::shielded_data::FlagsV6` (re-exported as `orchard::FlagsV6`).
- `orchard::shielded_data::ShieldedDataV6::{new, data, data_mut, into_inner}` (re-exported as
  `orchard::ShieldedDataV6`).
- `impl ZcashDeserialize for orchard::shielded_data::FlagsV6`
- `impl {ZcashSerialize, ZcashDeserialize} for Option<orchard::shielded_data::ShieldedDataV6>`
- `impl From<orchard::shielded_data::FlagsV6> for orchard::shielded_data::Flags`
- `block::Block::{ironwood_note_commitments, ironwood_nullifiers, ironwood_transactions_count}`
- `transaction::Transaction`:
  - `V6 { network_upgrade, lock_time, expiry_height, inputs, outputs, sapling_shielded_data,
    orchard_shielded_data, ironwood_shielded_data }`
  - `ironwood_actions`
  - `ironwood_flags`
  - `ironwood_shielded_data`
  - `ironwood_note_commitments`
  - `ironwood_nullifiers`
  - `ironwood_value_balance`
  - `has_ironwood_shielded_data`
  - `has_enough_ironwood_flags`
- `transaction::SigHasher::ironwood_bundle`
- `transaction::arbitrary::{fake_v6_orchard_shielded_data, fake_v6_transaction}`
- `value_balance::ValueBalance::{from_ironwood_amount, ironwood_amount, set_ironwood_value_balance}`
- `value_balance::ValueBalanceError::Ironwood`
- `parallel::tree::NoteCommitmentTrees`:
  - `ironwood`
  - `ironwood_subtree`
  - `update_ironwood_note_commitment_tree`
- `parallel::tree::NoteCommitmentTreeError::Ironwood`
- `primitives::zcash_history::V3` (the ZIP-221 Ironwood history node).
- `impl Version for zcash_history::version::V3`
- `primitives::zcash_history::Entry::from_raw_bytes_padded`
- `primitives::zcash_history::BlockCommitmentTreeRoots`, grouping a block's Sapling,
  Orchard, and Ironwood note commitment tree roots.

### Changed

- Migrated to `zcash_primitives 0.29.0-pre.0` (and the rest of the librustzcash NU6.3
  pre-release wave: `orchard 0.15.0-pre.1`, `zcash_address 0.13.0-pre.0`,
  `zcash_history 0.5.0-pre.0`, `zcash_protocol 0.10.0-pre.0`, `zcash_transparent 0.9.0-pre.0`).
- Migrated to `strum 0.27`.
- The following history-tree functions now take a
  `primitives::zcash_history::BlockCommitmentTreeRoots` struct grouping the Sapling,
  Orchard, and Ironwood roots by name, instead of separate positional root parameters:
  - `history_tree::HistoryTree::{from_block, push}`
  - `history_tree::NonEmptyHistoryTree::{from_block, push, try_extend}`
  - `primitives::zcash_history::Tree::{append_leaf, new_from_block}`
  - `primitives::zcash_history::Version::block_to_history_node`
- `value_balance::ValueBalance<NonNegative>::to_bytes` now returns `[u8; 48]`
  (was `[u8; 40]`), to include the Ironwood pool balance.

### Removed

- `transaction::Transaction::zip233_amount` (the abandoned ZIP-233 burn amount).

## [10.1.0] - 2026-06-18

### Added

- `parameters::constants::MAX_BLOCK_REORG_HEIGHT`: the maximum chain reorganisation height (1000).

## [10.0.0] - 2026-06-10

### Breaking Changes

- `Block::chain_value_pool_change()`: the `deferred_pool_balance_change` parameter type
  changed from `Option<DeferredPoolBalanceChange>` to `DeferredPoolBalanceChange`.

### Changed

- Updated mainnet and testnet checkpoints.

## [9.0.0] - 2026-06-02

### Added

- `NetworkUpgrade::Nu6_2` (consensus branch id `0x5437f330`), with activation heights
  3,364,600 on Mainnet and 4,052,000 on Testnet.
- `OrchardShieldedData::proof_size_is_canonical()`.
- `Network::orchard_canonical_proof_size_rule_active()` and
  `Network::is_orchard_temporarily_disabled()`.
- A configurable NU6.2 activation height for Testnets (`ConfiguredActivationHeights::nu6_2`).

### Changed

- The default Testnet's temporary Orchard-disabling soft-fork height now defaults to
  4,048,500; Regtest leaves it unset.

## [8.0.0] - 2026-05-28

### Removed

- `block::Height::coinbase_zcash_serialized_size()`
- `transaction`:
  - `builder` module
  - `Transaction::new_v4_coinbase()` and `new_v5_coinbase()`
- `transparent`:
  - `Input::new_coinbase()` and `extra_coinbase_data()`
  - `CoinbaseData` struct and its impls
  - `EXTRA_ZEBRA_COINBASE_DATA`, `GENESIS_COINBASE_DATA`, `MAX_COINBASE_DATA_LEN`,
    `MAX_COINBASE_HEIGHT_DATA_LEN` constants

### Changed

- `transparent::Input::Coinbase`:
  - `data` field type changed from `CoinbaseData` to `Vec<u8>`
  - `data` now stores only miner data (without height encoding)
- `block::Hash::max_allocation()` now returns `MAX_BLOCK_LOCATOR_LENGTH` (`101`,
  matching Bitcoin Core's `MAX_LOCATOR_SZ`); previously derived from
  `MAX_PROTOCOL_MESSAGE_LEN` (~65,535).
- `block::CountedHeader::max_allocation()` now returns `MAX_HEADERS_PER_MESSAGE`
  (`160`); previously ~1,409. Mitigates upfront preallocation by a
  post-handshake peer on `getblocks`/`getheaders` (CWE-770; same fix shape as
  [GHSA-xr93-pcq3-pxf8](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-xr93-pcq3-pxf8)).
- `serialization::zcash_deserialize_external_count` now caps the initial
  `Vec::with_capacity` reservation at `MAX_INITIAL_ALLOCATION = 1024` so a
  peer-supplied `CompactSize` cannot force a large allocation before any
  element bytes are read; the `Vec` grows naturally via `push()`. Complements
  the per-type `max_allocation()` caps (CWE-770).

### Added

- `block::MAX_BLOCK_LOCATOR_LENGTH: u64 = 101`.
- `block::Height`:
  - `impl From<block::Height> for i64`
  - `impl From<&block::Height> for i64`
  - `impl TryFrom<i64> for block::Height`
- `transparent`:
  - `Input::miner_data()`
  - `Input::coinbase_script()`
  - `impl TryFrom<transparent::Address> for zcash_transparent::address::TransparentAddress`
  - `derive(Copy)` on `transparent::Address`
- `transaction`:
  - `impl TryFrom<&[u8]> for AuthDigest`
  - `impl AsRef<[u8; 32]> for Hash`
  - `impl From<&[u8; 32]> for Hash`
- `serialization`:
  - `SerializationError::{Num, Opcode, Script}` variants
  - `impl ZcashSerialize for u8`

### Fixed

- `Block::chain_value_pool_change()` now propagates per-transaction
  `ValueBalanceError`s instead of silently dropping them via `flat_map(Result)`
  ([#10585](https://github.com/ZcashFoundation/zebra/issues/10585)).

## [7.0.0] - 2026-05-01

### Added

- `serialization::MAX_HEADERS_PER_MESSAGE: usize`.
- `transaction::VerifiedUnminedTx`:
  - `p2sh_sigop_count: u32`.
  - `block_sigop_count(&self) -> u32`.

### Changed

- Migrated to `zcash_primitives 0.27` (and the rest of the librustzcash 2026-04
  release wave), which replaces the yanked `core2` dependency with `corez`.
- `transaction::VerifiedUnminedTx::new` now takes an additional
  `p2sh_sigop_count: u32` parameter.

## [6.0.2] - 2026-04-17

This release fixes an important security issue:

- [CVE-2026-XXXXX: rk Identity Point Panic in Transaction Verification](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-452v-w3gx-72wg)

The impact of the issue for crate users will depend on the particular usage;
if you use it as a building block for a consensus node, you should update.

## [6.0.1] - 2026-03-26

This release fixes an important security issue:

- [CVE-2026-34202: Remote Denial of Service via Crafted V5 Transactions](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-qp6f-w4r3-h8wg)

The impact of the issue for crate users will depend on the particular usage;
if you use zebra-chain to parse untrusted transactions, a particularly crafted
transaction will raise a panic which will crash your application; you should
update.

### Fixed

- Fixed miner subsidy computation.

## [6.0.0] - 2026-03-12

### Breaking Changes

- Removed `zebra_chain::diagnostic::CodeTimer::finish` — replaced by `finish_desc` and `finish_inner`
- Removed `SubsidyError::SumOverflow` variant — replaced by `SubsidyError::Overflow` and `SubsidyError::Underflow`
- Removed `zebra_chain::parameters::subsidy::num_halvings` — replaced by `halving`
- Removed `VerifiedUnminedTx::sigops` field — replaced by `legacy_sigop_count`
- Removed `transparent::Output::new_coinbase` — replaced by `Output::new`
- Changed `block_subsidy` parameter renamed from `network` to `net` (no behavioral change)
- Changed `VerifiedUnminedTx::new` — added required `spent_outputs: Arc<Vec<Output>>` parameter

### Added

- Added `Amount::is_zero(&self) -> bool`
- Added `From<Height> for u32` and `From<Height> for u64` conversions
- Added `CodeTimer::start_desc(description: &'static str) -> Self`
- Added `CodeTimer::finish_desc(self, description: &'static str)`
- Added `CodeTimer::finish_inner` with optional file/line and description
- Added `SubsidyError::FoundersRewardNotFound`, `SubsidyError::Overflow`, `SubsidyError::Underflow` variants
- Added `founders_reward(net, height) -> Amount` — returns the founders reward amount for a given height
- Added `founders_reward_address(net, height) -> Option<Address>` — returns the founders reward address for a given height
- Added `halving(height, network) -> u32` — replaces removed `num_halvings`
- Added `Network::founder_address_list(&self) -> &[&str]`
- Added `NetworkUpgradeIter` struct
- Added `VerifiedUnminedTx::legacy_sigop_count: u32` field
- Added `VerifiedUnminedTx::spent_outputs: Arc<Vec<Output>>` field
- Added `transparent::Output::new(amount, lock_script) -> Output` — replaces removed `new_coinbase`

## [5.0.0] - 2026-02-05

### Breaking Changes

- `AtLeastOne<T>` is now a type alias for `BoundedVec<T, 1, { usize::MAX }>`.

### Added

- `BoundedVec` re-export.
- `OrchardActions` trait with `actions()` method.
- `ConfiguredFundingStreamRecipient::new_for()` method.
- `strum`, `bounded-vec` dependencies.

### Changed

- `parameters/network_upgrade/NetworkUpgrade` now derives `strum::EnumIter`

### Removed

- All constants from `parameters::network::subsidy`.
- `AtLeastOne<T>` struct (replaced with type alias to `BoundedVec`).

## [4.0.0] - 2026-01-21

### Breaking Changes

All `ParametersBuilder` methods and `Parameters::new_regtest()` now return `Result` types instead of `Self`:

- `Parameters::new_regtest()` - Returns `Result<Self, ParametersBuilderError>`
- `ParametersBuilder::clear_checkpoints()` - Returns `Result<Self, ParametersBuilderError>`
- `ParametersBuilder::to_network()` - Returns `Result<Network, ParametersBuilderError>`
- `ParametersBuilder::with_activation_heights()` - Returns `Result<Self, ParametersBuilderError>`
- `ParametersBuilder::with_checkpoints()` - Returns `Result<Self, ParametersBuilderError>`
- `ParametersBuilder::with_genesis_hash()` - Returns `Result<Self, ParametersBuilderError>`
- `ParametersBuilder::with_halving_interval()` - Returns `Result<Self, ParametersBuilderError>`
- `ParametersBuilder::with_network_magic()` - Returns `Result<Self, ParametersBuilderError>`
- `ParametersBuilder::with_network_name()` - Returns `Result<Self, ParametersBuilderError>`
- `ParametersBuilder::with_target_difficulty_limit()` - Returns `Result<Self, ParametersBuilderError>`

**Migration:**

- Chain builder calls with `?` operator: `.with_network_name("test")?`
- Or use `.expect()` if errors are unexpected: `.with_network_name("test").expect("valid name")`

## [3.1.0] - 2025-11-28

### Added

- Added `Output::is_dust()`
- Added `ONE_THIRD_DUST_THRESHOLD_RATE`

## [3.0.1] - 2025-11-17

### Added

- Added `From<SerializationError>` implementation for `std::io::Error`
- Added `InvalidMinFee` error variant to `zebra_chain::transaction::zip317::Error`
- Added `Transaction::zip233_amount()` method

## [3.0.0] - 2025-10-15

In this release we removed a significant amount of Sapling-related code in favor of upstream implementations.
These changes break the public API and may require updates in downstream crates. ([#9828](https://github.com/ZcashFoundation/zebra/issues/9828))

### Breaking Changes

- The `ValueCommitment` type no longer derives `Copy`.
- `zebra-chain::Errors` has new variants.
- `ValueCommitment::new` and `ValueCommitment::randomized` methods were removed.
- Constant `NU6_1_ACTIVATION_HEIGHT_TESTNET` was removed as is now part of `activation_heights` module.
- Structs `sapling::NoteCommitment`, `sapling::NotSmallOrderValueCommitment` and `sapling::tree::Node` were
  removed.

### Added

- Added `{sapling,orchard}::Root::bytes_in_display_order()`
- Added `bytes_in_display_order()` for multiple `sprout` types,
  as well for `orchard::tree::Root` and `Halo2Proof`.
- Added `CHAIN_HISTORY_ACTIVATION_RESERVED` as an export from the `block` module.
- Added `extend_funding_stream_addresses_as_required` field to `RegtestParameters` struct
- Added `extend_funding_stream_addresses_as_required` field to `DTestnetParameters` struct

### Removed

- Removed call to `check_funding_stream_address_period` in `convert_with_default()`

## [2.0.0] - 2025-08-07

Support for NU6.1 testnet activation; added testnet activation height for NU6.1.

### Breaking Changes

- Renamed `legacy_sigop_count` to `sigops` in `VerifiedUnminedTx`
- Added `SubsidyError::OneTimeLockboxDisbursementNotFound` enum variant
- Removed `zebra_chain::parameters::subsidy::output_amounts()`
- Refactored `{pre, post}_nu6_funding_streams` fields in `testnet::{Parameters, ParametersBuilder}` into one `BTreeMap``funding_streams` field
- Removed `{PRE, POST}_NU6_FUNDING_STREAMS_{MAINNET, TESTNET}`;
  they're now part of `FUNDING_STREAMS_{MAINNET, TESTNET}`.
- Removed `ConfiguredFundingStreams::empty()`
- Changed `ConfiguredFundingStreams::convert_with_default()` to take
  an `Option<FundingStreams>`.

### Added

- Added `new_from_zec()`, `new()`, `div_exact()` methods for `Amount<NonNegative>`
- Added `checked_sub()` method for `Amount`
- Added `DeferredPoolBalanceChange` newtype wrapper around `Amount`s representing deferred pool balance changes
- Added `Network::lockbox_disbursement_total_amount()` and
  `Network::lockbox_disbursements()` methods
- Added `NU6_1_LOCKBOX_DISBURSEMENTS_{MAINNET, TESTNET}`, `POST_NU6_1_FUNDING_STREAM_FPF_ADDRESSES_TESTNET`, and `NU6_1_ACTIVATION_HEIGHT_TESTNET` constants
- Added `ConfiguredLockboxDisbursement`
- Added `ParametersBuilder::{with_funding_streams(), with_lockbox_disbursements()}` and
  `Parameters::{lockbox_disbursement_total_amount(), lockbox_disbursements()}` methods

## [1.0.0] - 2025-07-11

First "stable" release. However, be advised that the API may still greatly
change so major version bumps can be common.
