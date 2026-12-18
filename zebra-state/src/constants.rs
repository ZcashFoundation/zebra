//! Constants that impact state behaviour.

use lazy_static::lazy_static;
use regex::Regex;
use semver::Version;

// For doc comment links
#[allow(unused_imports)]
use crate::{
    config::{self, Config},
    constants,
};

use zebra_chain::block::MAX_BLOCK_BYTES;
pub use zebra_chain::transparent::MIN_TRANSPARENT_COINBASE_MATURITY;

/// The maximum chain reorganisation height; it bounds the length of the best
/// non-finalized chain. The value lives in `zebra-chain` so tooling (e.g.
/// `zebra-checkpoints`) can use it without depending on `zebra-state`.
pub const MAX_BLOCK_REORG_HEIGHT: u32 = zebra_chain::parameters::constants::MAX_BLOCK_REORG_HEIGHT;

/// The directory name used to distinguish the state database from Zebra's other databases or flat files.
pub const STATE_DATABASE_KIND: &str = "state";

/// The database format major version, incremented each time the on-disk database format has a
/// breaking data format change.
///
/// Breaking changes include:
/// - deleting a column family, or
/// - changing a column family's data format in an incompatible way.
///
/// Breaking changes become minor version changes if:
/// - we previously added compatibility code, and
/// - it's available in all supported Zebra versions.
///
/// Instead of using this constant directly, use [`constants::state_database_format_version_in_code()`]
/// or [`config::database_format_version_on_disk()`] to get the full semantic format version.
const DATABASE_FORMAT_VERSION: u64 = 30;

/// The database format minor version, incremented each time the on-disk database format has a
/// significant data format change.
///
/// Significant changes include:
/// - adding new column families,
/// - changing the format of a column family in a compatible way, or
/// - breaking changes with compatibility code in all supported Zebra versions.
///
/// Version history:
/// - 30.1.0: adds the `header_by_height` and `height_by_header_hash` column families, which hold
///   the block headers that headers-first sync has verified ahead of their bodies, and their
///   reverse index. They are created empty when the database is opened, and rows at or below the
///   finalized tip are stale duplicates that the header writer deletes. Older 30.0 readers keep
///   the new column families when they open the database, and ignore them.
/// - 30.0.0: reuse v29 caches without rewriting historical value pools or block info.
///   New records support the Future Dev and Legal Defense Fund Lockbox. Keep a separate
///   v29 backup for rollback because startup moves the network directory to v30.
///   Post-quantum (PQ) transparent coins share this version. A PQ coin's `utxo_by_out_loc` row is
///   its value with the top bit set, then its format, scheme and commitment. Legacy rows keep
///   their bytes, because a legacy value is at most `MAX_MONEY` and never sets that bit. A v29
///   reader panics on a PQ row, so it must not open a v30 database.
///   The PQ key index adds the `balance_by_pq_key` column family, and PQ key rows in the
///   address location column families. A reused v29 database has no PQ coins, so its PQ key
///   index starts empty.
/// - 29.0.0: the NU7 Network Sustainability Mechanism pool widens new `ValueBalance` writes from
///   48 to 56 bytes and `BlockInfo` writes from 52 to 60 bytes. Legacy records remain readable with
///   a zero NSM balance. The registered upgrade reuses compatible v28 state by moving its network
///   directory to `state/v29`, without a resync or record migration. Retain a v28 backup for rollback:
///   disabling old-database cleanup does not prevent this move, and v28 readers cannot use new records.
/// - 28.0.0: the NU6.3 Ironwood shielded pool. Adds the `ironwood_*` column families (initially
///   empty) and widens the chain value pool `ValueBalance` serialization from 40 to 48 bytes for
///   the `ironwood` pool (read code accepts 32/40/48-byte records). Also widens the history-tree
///   `zcash_history::Entry` records from 253 to 326 bytes, because NU6.3 adds Ironwood fields to
///   `zcash_history::NodeData` (read code accepts the legacy 253-byte width and zero-pads it up to
///   the current width). New CFs are created and the wider records are read in place when the
///   database is opened, so this is a major bump that is restorable from the previous major
///   database format version (no resync, no data migration).
const DATABASE_FORMAT_MINOR_VERSION: u64 = 1;

/// The database format patch version, incremented each time the on-disk database format has a
/// significant format compatibility fix.
const DATABASE_FORMAT_PATCH_VERSION: u64 = 0;

/// Returns the full semantic version of the currently running state database format code.
///
/// This is the version implemented by the Zebra code that's currently running,
/// the version on disk can be different.
pub fn state_database_format_version_in_code() -> Version {
    Version {
        major: DATABASE_FORMAT_VERSION,
        minor: DATABASE_FORMAT_MINOR_VERSION,
        patch: DATABASE_FORMAT_PATCH_VERSION,
        pre: semver::Prerelease::EMPTY,
        #[cfg(feature = "indexer")]
        build: semver::BuildMetadata::new("indexer").expect("hard-coded value should be valid"),
        #[cfg(not(feature = "indexer"))]
        build: semver::BuildMetadata::EMPTY,
    }
}

/// The name of the file containing the database version.
///
/// Note: This file has historically omitted the major database version.
///
/// Use [`Config::version_file_path()`] to get the path to this file.
pub(crate) const DATABASE_FORMAT_VERSION_FILE_NAME: &str = "version";

/// The maximum number of blocks to check for NU5 transactions,
/// before we assume we are on a pre-NU5 legacy chain.
///
/// Zebra usually only has to check back a few blocks on mainnet, but on testnet it can be a long
/// time between v5 transactions.
pub const MAX_LEGACY_CHAIN_BLOCKS: usize = 100_000;

/// The maximum number of non-finalized chain forks Zebra will track.
/// When this limit is reached, we drop the chain with the lowest work.
///
/// When the network is under heavy transaction load, there are around 5 active forks in the last
/// 100 blocks. (1 fork per 20 blocks.) When block propagation is efficient, there is around
/// 1 fork per 300 blocks.
///
/// This limits non-finalized chain memory, in the worst case, to around:
/// `10 forks * 1000 blocks * 2 MB per block = 20 GB`
pub const MAX_NON_FINALIZED_CHAIN_FORKS: usize = 10;

/// The maximum number of non-finalized chain forks Zebra will track on test networks.
///
/// Minimum-difficulty blocks can create many equal-work sibling forks at once (#11133). A fork of
/// coinbase-only blocks copies about 2.7 MB of indexes, so 100 of them use about 270 MB. Forks
/// over busy blocks are much larger, so Zebra also limits the index entries of all chains, to
/// [`MAX_NON_FINALIZED_INDEX_ENTRIES_TEST_NETWORKS`] on test networks.
pub const MAX_NON_FINALIZED_CHAIN_FORKS_TEST_NETWORKS: usize = 100;

/// The minimum number of blocks Zebra keeps in the best non-finalized chain when the index entry
/// limit makes it finalize blocks before the chain reaches [`MAX_BLOCK_REORG_HEIGHT`].
///
/// zcashd does not reorganize more than 99 blocks.
pub(crate) const MIN_NON_FINALIZED_BLOCKS_OVER_INDEX_LIMIT: u32 = 100;

/// The maximum total number of index entries in all non-finalized chains on test networks.
///
/// Test networks have a lower limit than Mainnet, because they keep ten times as many forks.
///
/// Chains index their blocks, transactions, transparent outputs and spends, and nullifiers, at
/// about 1 KB per entry, and count the blocks they share with other chains once. When the total
/// passes this limit, Zebra drops the chain with the lowest work, but keeps the best chain and the
/// most recently inserted chain.
///
/// If the best and newest chains alone pass the limit, Zebra also finalizes blocks early, but keeps
/// at least 100 blocks.
pub const MAX_NON_FINALIZED_INDEX_ENTRIES_TEST_NETWORKS: usize = 2_000_000;

/// The maximum total number of index entries in all non-finalized chains on Mainnet.
///
/// Zebra counts entries, drops chains, and finalizes blocks early as it does for
/// [`MAX_NON_FINALIZED_INDEX_ENTRIES_TEST_NETWORKS`].
///
/// A block filled with the smallest transparent outputs has about 62,000 entries, so this is
/// the size of [`MIN_NON_FINALIZED_BLOCKS_OVER_INDEX_LIMIT`] of the densest blocks, which use about
/// 5 GB. A lower limit would not save memory, because Zebra keeps that many blocks anyway.
pub const MAX_NON_FINALIZED_INDEX_ENTRIES: usize = 6_200_000;

/// The maximum number of block hashes allowed in `getblocks` responses in the Zcash network protocol.
pub const MAX_FIND_BLOCK_HASHES_RESULTS: u32 = 500;

/// The maximum number of block headers allowed in `getheaders` responses in the Zcash network protocol.
pub const MAX_FIND_BLOCK_HEADERS_RESULTS: u32 = 160;

/// The maximum number of blocks in a [`ReadResponse::RawBlocks`](crate::ReadResponse::RawBlocks).
pub const MAX_RAW_BLOCKS_RESULTS: u32 = 64;

/// The maximum size in bytes of the blocks in a
/// [`ReadResponse::RawBlocks`](crate::ReadResponse::RawBlocks): 8 blocks of the maximum size.
pub const MAX_RAW_BLOCKS_BYTES: u64 = 8 * MAX_BLOCK_BYTES;

/// The maximum number of invalidated block records.
///
/// Each record can hold a chain of invalidated descendants up to the rollback
/// window ([`MAX_BLOCK_REORG_HEIGHT`]) deep, so this limits the memory use, in
/// the worst case, to around:
/// `100 entries * up to 1000 blocks * 2 MB per block = 200 GB`
pub const MAX_INVALIDATED_BLOCKS: usize = 100;

lazy_static! {
    /// Regex that matches the panic when another process holds the state database lock.
    pub static ref LOCK_FILE_ERROR: Regex = Regex::new("is locked by another process").expect("regex is valid");
}
