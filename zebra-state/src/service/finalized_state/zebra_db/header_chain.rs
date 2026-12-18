//! The header chain: block headers stored ahead of their bodies (format 30.1.0).
//!
//! Headers-first sync validates headers and stores them before it downloads
//! the bodies. These headers must not change what the rest of Zebra sees as
//! the block chain, so they live in their own column families instead of
//! `block_header_by_height`, `hash_by_height` and `height_by_hash`:
//! - [`HEADER_BY_HEIGHT`]: `Height` → `block::Header`, the best header chain
//!   at heights above the finalized tip, and
//! - [`HEIGHT_BY_HEADER_HASH`]: `block::Hash` → `Height`, its reverse index.
//!
//! # Authoritative rows
//!
//! A row is authoritative only above the finalized tip. The block commit path
//! never touches these column families, so a row at or below the finalized
//! tip is a stale duplicate of a committed block. Reads ignore stale rows,
//! and the header writer deletes them before the state answers its first
//! request, before each batch, and every second while it is idle (see
//! [`DiskWriteBatch::prepare_header_chain_gc`]).
//!
//! The header chain tip is the last authoritative row, or the finalized tip
//! when there are none. Above the finalized tip the header chain is
//! contiguous, and its lowest row links to the finalized tip, once the header
//! writer has collected stale rows: the block writer can finalize another
//! block just below a header batch the header writer is writing. A read can
//! also interleave with a header batch that replaces stored rows. So readers
//! that walk the header chain check that each header links to the one below
//! it.

use std::sync::Arc;

use zebra_chain::block::{self, Height};

use crate::service::finalized_state::{
    disk_db::DiskWriteBatch, TypedColumnFamily, WriteTypedBatch, ZebraDb,
};

#[cfg(test)]
mod tests;

/// The column family name: `Height` → `block::Header`.
pub const HEADER_BY_HEIGHT: &str = "header_by_height";

/// The column family name: `block::Hash` → `Height`.
pub const HEIGHT_BY_HEADER_HASH: &str = "height_by_header_hash";

/// The most stale rows one garbage collection deletes, so a write that follows
/// a long run of body commits doesn't stall the header writer. The header
/// writer also collects every second while it has no batch to commit.
pub const MAX_HEADER_GC_ROWS: usize = 10_000;

/// The type for reading the header chain's headers from the database.
pub type HeaderByHeightCf<'cf> = TypedColumnFamily<'cf, Height, block::Header>;

/// The type for reading the header chain's reverse index from the database.
pub type HeightByHeaderHashCf<'cf> = TypedColumnFamily<'cf, block::Hash, Height>;

impl ZebraDb {
    /// Returns a typed handle to the `header_by_height` column family.
    pub(crate) fn header_by_height_cf(&self) -> HeaderByHeightCf<'_> {
        HeaderByHeightCf::new(&self.db, HEADER_BY_HEIGHT)
            .expect("column family was created when database was created")
    }

    /// Returns a typed handle to the `height_by_header_hash` column family.
    pub(crate) fn height_by_header_hash_cf(&self) -> HeightByHeaderHashCf<'_> {
        HeightByHeaderHashCf::new(&self.db, HEIGHT_BY_HEADER_HASH)
            .expect("column family was created when database was created")
    }

    /// Returns `true` if a header chain row at `height` is authoritative: it is
    /// above the finalized tip.
    fn is_authoritative_header_height(&self, height: Height) -> bool {
        self.finalized_tip_height()
            .is_none_or(|finalized_tip| height > finalized_tip)
    }

    /// The tip of the stored header chain, if it is above the finalized tip.
    pub fn stored_header_tip(&self) -> Option<(Height, block::Hash)> {
        let (height, header) = self.header_by_height_cf().zs_last_key_value()?;

        self.is_authoritative_header_height(height)
            .then(|| (height, header.hash()))
    }

    /// The tip of the header chain: the stored header tip, or the finalized tip
    /// if no header is stored above it. `None` before genesis is committed.
    pub fn header_chain_tip(&self) -> Option<(Height, block::Hash)> {
        self.stored_header_tip().or_else(|| self.tip())
    }

    /// The header at `height` on the header chain: the finalized block's header
    /// at or below the finalized tip, or the stored header above it.
    ///
    /// The block writer can finalize `height` during this call, so this checks
    /// the finalized tip before and after reading the stored row, and otherwise
    /// reads the finalized block, whose rows are never deleted.
    pub fn any_header(&self, height: Height) -> Option<Arc<block::Header>> {
        if let Some(header) = self.stored_header(height) {
            return Some(Arc::new(header));
        }

        self.block_header(height.into())
    }

    /// The hash at `height` on the header chain.
    ///
    /// Reads in the same order as [`Self::any_header`].
    pub fn header_chain_hash(&self, height: Height) -> Option<block::Hash> {
        if let Some(header) = self.stored_header(height) {
            return Some(header.hash());
        }

        self.hash(height)
    }

    /// The stored header row at `height`, if `height` is above the finalized
    /// tip both before and after the row is read.
    fn stored_header(&self, height: Height) -> Option<block::Header> {
        if !self.is_authoritative_header_height(height) {
            return None;
        }

        let header = self.header_by_height_cf().zs_get(&height)?;

        // The block writer finalized `height` after the first check, so the
        // finalized block is the header chain there.
        self.is_authoritative_header_height(height)
            .then_some(header)
    }

    /// The height of `hash` on the header chain: a finalized block, or a
    /// stored header above the finalized tip.
    ///
    /// The block writer can finalize `hash` during this call, and the header
    /// writer can then delete its stored rows. So this reads the stored row
    /// first and the finalized block last, whose rows are never deleted.
    pub fn header_chain_height(&self, hash: block::Hash) -> Option<Height> {
        // A stale row can name a block that the finalized chain doesn't have,
        // so check the hash at that height.
        self.height_by_header_hash_cf()
            .zs_get(&hash)
            .filter(|height| self.header_chain_hash(*height) == Some(hash))
            .or_else(|| self.height(hash))
    }
}

impl DiskWriteBatch {
    /// Prepares `headers`, starting at `first_height`, as header chain rows in
    /// this batch.
    ///
    /// The caller has checked that the headers are contiguous, that they link
    /// to the header chain at `first_height - 1`, and that every stored row
    /// at or above `first_height` is deleted in the same batch.
    pub fn prepare_header_chain_append(
        &mut self,
        db: &ZebraDb,
        first_height: Height,
        headers: &[Arc<block::Header>],
    ) {
        let mut height = first_height;

        for header in headers {
            let hash = header.hash();

            let _ = self.header_rows(db).zs_insert(&height, header);
            let _ = self.reverse_header_rows(db).zs_insert(&hash, &height);

            height = height
                .next()
                .expect("header heights are checked against the maximum before commit");
        }
    }

    /// Prepares the deletion of every stored header chain row at or above
    /// `from` in this batch, and returns how many rows it deletes.
    pub fn prepare_header_chain_truncate(&mut self, db: &ZebraDb, from: Height) -> usize {
        let rows: Vec<(Height, block::Header)> = db
            .header_by_height_cf()
            .zs_forward_range_iter(from..)
            .collect();

        self.delete_header_rows(db, &rows)
    }

    /// Prepares the deletion of at most [`MAX_HEADER_GC_ROWS`] stale header
    /// chain rows, those at or below the finalized tip, in this batch, and
    /// returns how many rows it deletes.
    pub fn prepare_header_chain_gc(&mut self, db: &ZebraDb) -> usize {
        let Some(finalized_tip) = db.finalized_tip_height() else {
            return 0;
        };

        let rows: Vec<(Height, block::Header)> = db
            .header_by_height_cf()
            .zs_forward_range_iter(..=finalized_tip)
            .take(MAX_HEADER_GC_ROWS)
            .collect();

        self.delete_header_rows(db, &rows)
    }

    /// Prepares the deletion of `rows` and their reverse index rows in this
    /// batch, and returns how many rows it deletes.
    fn delete_header_rows(&mut self, db: &ZebraDb, rows: &[(Height, block::Header)]) -> usize {
        for (height, header) in rows {
            let _ = self.header_rows(db).zs_delete(height);
            let _ = self.reverse_header_rows(db).zs_delete(&header.hash());
        }

        rows.len()
    }

    /// Returns a typed writer for `header_by_height` rows in this batch.
    fn header_rows<'cf>(
        &'cf mut self,
        db: &'cf ZebraDb,
    ) -> WriteTypedBatch<'cf, Height, block::Header, &'cf mut DiskWriteBatch> {
        db.header_by_height_cf().with_batch_for_writing(self)
    }

    /// Returns a typed writer for `height_by_header_hash` rows in this batch.
    fn reverse_header_rows<'cf>(
        &'cf mut self,
        db: &'cf ZebraDb,
    ) -> WriteTypedBatch<'cf, block::Hash, Height, &'cf mut DiskWriteBatch> {
        db.height_by_header_hash_cf().with_batch_for_writing(self)
    }
}
