//! Reading address indexes.
//!
//! The post-quantum (PQ) key reads in [`super::pq_key`] share these reads through
//! [`IndexKeys`].

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    ops::RangeInclusive,
};

use zebra_chain::{
    amount::{self, Amount, NegativeAllowed, NonNegative},
    block::Height,
    transaction, transparent,
};

use crate::{
    service::{finalized_state::ZebraDb, non_finalized_state::Chain},
    BoxError, OutputLocation, TransactionLocation,
};

pub mod balance;
pub mod tx_id;
pub mod utxo;

/// The keys of a transparent index read: transparent addresses, or PQ locks.
///
/// The address and PQ key reads merge the finalized index with the best non-finalized chain in
/// the same way. They differ only in these queries.
pub(crate) trait IndexKeys {
    /// The type of the unspent outputs that the index holds.
    type Output: Clone;

    /// Returns the number of keys.
    fn key_count(&self) -> usize;

    /// Returns the total balance and received balance of the keys in the finalized state, or an
    /// error if a block commit during the read made the balances add up to more than
    /// `MAX_MONEY`.
    fn finalized_balance(&self, db: &ZebraDb) -> amount::Result<(Amount<NonNegative>, u64)>;

    /// Returns the balance change and received total of the keys in the blocks of `chain` at
    /// `min_height` and above.
    fn chain_balance_change(
        &self,
        chain: &Chain,
        min_height: Height,
    ) -> (Amount<NegativeAllowed>, u64);

    /// Returns the unspent outputs of the keys in the finalized chain `query_height_range`, at
    /// most `limit` of them, the first in chain order.
    fn finalized_utxos(
        &self,
        db: &ZebraDb,
        query_height_range: RangeInclusive<Height>,
        limit: Option<usize>,
    ) -> BTreeMap<OutputLocation, Self::Output>;

    /// Returns the outputs that `chain` creates for the keys in `query_height_range` and doesn't
    /// spend, at most `max_entries` of them, and the outputs of the keys that `chain` spends.
    fn chain_utxo_changes(
        &self,
        chain: &Chain,
        query_height_range: &RangeInclusive<Height>,
        max_entries: Option<usize>,
    ) -> (
        BTreeMap<OutputLocation, Self::Output>,
        BTreeSet<OutputLocation>,
    );

    /// Returns the number of outputs of the keys that `chain` spends.
    fn chain_spent_utxo_count(&self, chain: &Chain) -> usize;

    /// Returns the transactions that send to or spend from the keys, in the finalized chain
    /// `query_height_range`, at most `limit` of them, the first in chain order, or an error if a
    /// read-only secondary database has not yet replayed `hash_by_tx_loc`.
    fn finalized_tx_ids(
        &self,
        db: &ZebraDb,
        query_height_range: RangeInclusive<Height>,
        limit: Option<usize>,
    ) -> Result<BTreeMap<TransactionLocation, transaction::Hash>, BoxError>;

    /// Returns the transactions that send to or spend from the keys in `chain`, within
    /// `query_height_range`, at most `max_entries` of them, the first in chain order.
    fn chain_tx_ids(
        &self,
        chain: &Chain,
        query_height_range: RangeInclusive<Height>,
        max_entries: Option<usize>,
    ) -> BTreeMap<TransactionLocation, transaction::Hash>;
}

impl IndexKeys for HashSet<transparent::Address> {
    type Output = transparent::Output;

    fn key_count(&self) -> usize {
        self.len()
    }

    fn finalized_balance(&self, db: &ZebraDb) -> amount::Result<(Amount<NonNegative>, u64)> {
        db.try_partial_finalized_transparent_balance(self)
    }

    fn chain_balance_change(
        &self,
        chain: &Chain,
        min_height: Height,
    ) -> (Amount<NegativeAllowed>, u64) {
        chain.partial_transparent_balance_change_from(self, min_height)
    }

    fn finalized_utxos(
        &self,
        db: &ZebraDb,
        query_height_range: RangeInclusive<Height>,
        limit: Option<usize>,
    ) -> BTreeMap<OutputLocation, Self::Output> {
        db.partial_finalized_address_utxos(self, query_height_range, limit)
    }

    fn chain_utxo_changes(
        &self,
        chain: &Chain,
        query_height_range: &RangeInclusive<Height>,
        max_entries: Option<usize>,
    ) -> (
        BTreeMap<OutputLocation, Self::Output>,
        BTreeSet<OutputLocation>,
    ) {
        chain.partial_transparent_utxo_changes(self, query_height_range, max_entries)
    }

    fn chain_spent_utxo_count(&self, chain: &Chain) -> usize {
        chain.partial_transparent_spent_utxo_count(self)
    }

    fn finalized_tx_ids(
        &self,
        db: &ZebraDb,
        query_height_range: RangeInclusive<Height>,
        limit: Option<usize>,
    ) -> Result<BTreeMap<TransactionLocation, transaction::Hash>, BoxError> {
        db.try_partial_finalized_transparent_tx_ids(self, query_height_range, limit)
    }

    fn chain_tx_ids(
        &self,
        chain: &Chain,
        query_height_range: RangeInclusive<Height>,
        max_entries: Option<usize>,
    ) -> BTreeMap<TransactionLocation, transaction::Hash> {
        chain.partial_transparent_tx_ids(self, query_height_range, max_entries)
    }
}
