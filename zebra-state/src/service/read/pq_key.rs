//! Reading the post-quantum (PQ) key index.
//!
//! These reads are the transparent address reads in [`super::address`], with PQ locks in place
//! of addresses and PQ outputs in place of legacy outputs. They merge the finalized index with
//! the best non-finalized chain in the same way, so they retry with a new best chain snapshot
//! when finalization drops the fork of the one they took.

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

use super::address::IndexKeys;

pub mod balance;
pub mod tx_id;
pub mod utxo;

impl IndexKeys for HashSet<transparent::PqLock> {
    type Output = transparent::PqOutput;

    fn key_count(&self) -> usize {
        self.len()
    }

    fn finalized_balance(&self, db: &ZebraDb) -> amount::Result<(Amount<NonNegative>, u64)> {
        db.partial_finalized_pq_balance(self)
    }

    fn chain_balance_change(
        &self,
        chain: &Chain,
        min_height: Height,
    ) -> (Amount<NegativeAllowed>, u64) {
        chain.partial_pq_balance_change_from(self, min_height)
    }

    fn finalized_utxos(
        &self,
        db: &ZebraDb,
        query_height_range: RangeInclusive<Height>,
        limit: Option<usize>,
    ) -> BTreeMap<OutputLocation, Self::Output> {
        db.partial_finalized_pq_key_utxos(self, query_height_range, limit)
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
        chain.partial_pq_utxo_changes(self, query_height_range, max_entries)
    }

    fn chain_spent_utxo_count(&self, chain: &Chain) -> usize {
        chain.partial_pq_spent_utxo_count(self)
    }

    fn finalized_tx_ids(
        &self,
        db: &ZebraDb,
        query_height_range: RangeInclusive<Height>,
        limit: Option<usize>,
    ) -> Result<BTreeMap<TransactionLocation, transaction::Hash>, BoxError> {
        db.try_partial_finalized_pq_tx_ids(self, query_height_range, limit)
    }

    fn chain_tx_ids(
        &self,
        chain: &Chain,
        query_height_range: RangeInclusive<Height>,
        max_entries: Option<usize>,
    ) -> BTreeMap<TransactionLocation, transaction::Hash> {
        chain.partial_pq_tx_ids(self, query_height_range, max_entries)
    }
}
