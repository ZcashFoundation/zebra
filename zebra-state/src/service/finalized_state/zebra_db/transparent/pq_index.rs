//! The post-quantum (PQ) key index: the finalized PQ coins, and the transactions that create or
//! spend them, by the lookup key of each coin's lock.
//!
//! The lookup key is the lock's format, scheme and 32-byte commitment, 34 bytes in all. This
//! module calls it the key. The index copies the transparent address index, with keys in place
//! of addresses.
//!
//! # Why the index uses the lookup key
//!
//! A t-address is the 20-byte hash of a script. A PQ coin has no script: its commitment is the
//! only data it stores. Hashing the commitment to 20 bytes would cut its collision resistance to
//! about 80 bits against classical attacks and 53 bits against quantum attacks. It would also
//! make the index compute a value that the chain never carries. The key keeps the format and the
//! scheme, because the same commitment under another scheme is a different lock with different
//! spend rules.
//!
//! # Column families
//!
//! Key balances have a column family of their own, [`BALANCE_BY_PQ_KEY`], because a 34-byte key
//! is longer than the 21-byte address key of `balance_by_transparent_addr`. A key's balance row
//! holds its balance, its received total and its location, like an address balance row. The
//! column family uses the address balance merge operator.
//!
//! A key's location is the location of the first PQ output locked to the key. The location rows
//! of a key share `utxo_loc_by_transparent_addr_loc` and `tx_loc_by_transparent_addr_loc` with
//! address rows. Each row starts with its key or address location, so a range read from one
//! location returns the rows of one key or one address. The PQ key reads therefore use the
//! address range reads unchanged.
//!
//! # Invariants
//!
//! - **Debit before credit.** Within each transaction, the writer debits the keys of the PQ coins
//!   it spends before it credits the keys of its PQ outputs. Every intermediate key balance then
//!   stays inside the money range, even when a transaction respends a coin to its own key. The
//!   address index uses the same order.
//! - **Insert before delete.** Within each block, the writer inserts the location rows of new PQ
//!   outputs before it deletes the location rows of spent PQ coins. A coin created and spent in
//!   one block then ends deleted.
//! - **Never delete a zero balance row.** Every location row of a key starts with the location
//!   that the key's balance row holds. An unspent zero-value coin leaves the balance and the
//!   received total at zero, so a zero balance row can still anchor location rows. Without the
//!   row, the next block that spends the coin finds no balance for its key, and the commit
//!   panics. The writers never delete balance rows. A future rollback must delete a balance row
//!   only when it removes the key's first output.
//! - **No key location equals an address location.** A key location is the location of a PQ
//!   output, and an address location is the location of a legacy output. No output is both, so
//!   the shared column families never mix the rows of a key with the rows of an address.
//! - **The address index never indexes a PQ coin.** A PQ coin's legacy script is the
//!   `OP_RETURN` placeholder, which has no address.
//!
//! # Correctness
//!
//! [`crate::constants::state_database_format_version_in_code()`] must be incremented
//! each time the database format (column, serialization, etc) changes.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ops::RangeInclusive,
    sync::Arc,
};

use zebra_chain::{
    amount::{Amount, Constraint, NonNegative},
    block::Height,
    transaction::{self, Transaction},
    transparent,
};

use crate::service::finalized_state::{
    disk_db::{DiskDb, DiskWriteBatch, ReadDisk, WriteDisk},
    disk_format::{
        transparent::{
            AddressBalanceLocation, AddressBalanceLocationInner, AddressLocation,
            AddressTransaction, AddressUnspentOutput, OutputLocation, PqKeyBalanceLocationUpdates,
        },
        TransactionLocation,
    },
    zebra_db::ZebraDb,
};

use super::{sum_balances, truncate_to_limit};

/// The name of the [balance](AddressBalanceLocation) by PQ lookup key column family.
pub const BALANCE_BY_PQ_KEY: &str = "balance_by_pq_key";

impl ZebraDb {
    // Read PQ key index methods

    /// Returns the [`AddressBalanceLocation`] of the PQ coins locked to `key`, if it is in the
    /// finalized state.
    #[allow(clippy::unwrap_in_result)]
    pub fn pq_key_balance_location(
        &self,
        key: &transparent::PqLock,
    ) -> Option<AddressBalanceLocation> {
        let balance_by_pq_key = self.db.cf_handle(BALANCE_BY_PQ_KEY).unwrap();

        self.db.zs_get(&balance_by_pq_key, key)
    }

    /// Returns the balance and received balance of the PQ coins locked to `key`, if it is in the
    /// finalized state.
    pub fn pq_key_balance(&self, key: &transparent::PqLock) -> Option<(Amount<NonNegative>, u64)> {
        self.pq_key_balance_location(key)
            .map(|abl| (abl.balance(), abl.received()))
    }

    /// Returns the location of the first PQ output locked to `key`, if it is in the finalized
    /// state.
    ///
    /// The address location column families use this location in place of the key.
    pub fn pq_key_location(&self, key: &transparent::PqLock) -> Option<AddressLocation> {
        self.pq_key_balance_location(key)
            .map(|abl| abl.address_location())
    }

    /// Returns the unspent PQ outputs locked to `key` in the finalized chain
    /// `query_height_range`, at most `limit` of them.
    ///
    /// If the key has no finalized UTXOs, or the `query_height_range` is totally outside the
    /// finalized block range, returns an empty list.
    pub fn pq_key_utxos(
        &self,
        key: &transparent::PqLock,
        query_height_range: RangeInclusive<Height>,
        limit: Option<usize>,
    ) -> BTreeMap<OutputLocation, transparent::PqOutput> {
        let output_locations = self.pq_key_unspent_output_locations(key, query_height_range, limit);

        self.pq_outputs_by_locations(output_locations)
    }

    /// Returns the unspent output locations of the PQ coins locked to `key` in the finalized
    /// chain `query_height_range`, at most `limit` of them.
    fn pq_key_unspent_output_locations(
        &self,
        key: &transparent::PqLock,
        query_height_range: RangeInclusive<Height>,
        limit: Option<usize>,
    ) -> BTreeSet<OutputLocation> {
        let Some(key_location) = self.pq_key_location(key) else {
            return BTreeSet::new();
        };

        // Skip this key if its first UTXO is after the end height.
        if key_location.height() > *query_height_range.end() {
            return BTreeSet::new();
        }

        self.address_utxo_locations(key_location, query_height_range, limit)
            .iter()
            .map(|key_out_loc| key_out_loc.unspent_output_location())
            .collect()
    }

    /// Returns the PQ outputs at `output_locations`.
    fn pq_outputs_by_locations(
        &self,
        output_locations: BTreeSet<OutputLocation>,
    ) -> BTreeMap<OutputLocation, transparent::PqOutput> {
        // Ignore any outputs spent by blocks committed during this query
        output_locations
            .into_iter()
            .filter_map(|output_location| {
                let output = self
                    .utxo_by_location(output_location)?
                    .utxo
                    .pq_output()
                    .expect("the PQ key index only holds PQ coins");
                Some((output_location, output))
            })
            .collect()
    }

    /// Returns the IDs of the transactions that send to or spend from `key`, in the finalized
    /// chain `query_height_range`, at most `limit` of them.
    ///
    /// If the key has no finalized sends or receives, or the `query_height_range` is totally
    /// outside the finalized block range, returns an empty list.
    pub fn pq_key_tx_ids(
        &self,
        key: &transparent::PqLock,
        query_height_range: RangeInclusive<Height>,
        limit: Option<usize>,
    ) -> BTreeMap<TransactionLocation, transaction::Hash> {
        let transaction_locations = self.pq_key_tx_locations(key, query_height_range, limit);

        self.tx_ids_by_locations(transaction_locations)
    }

    /// Returns the locations of the transactions that send to or spend from `key`, in the
    /// finalized chain `query_height_range`, at most `limit` of them.
    fn pq_key_tx_locations(
        &self,
        key: &transparent::PqLock,
        query_height_range: RangeInclusive<Height>,
        limit: Option<usize>,
    ) -> BTreeSet<TransactionLocation> {
        let Some(key_location) = self.pq_key_location(key) else {
            return BTreeSet::new();
        };

        // Skip this key if it was first used after the end height. Nothing can spend from a key
        // before its first output.
        if key_location.height() > *query_height_range.end() {
            return BTreeSet::new();
        }

        self.address_transaction_locations(key_location, query_height_range, limit)
            .iter()
            .map(|key_tx_loc| key_tx_loc.transaction_location())
            .collect()
    }

    // PQ key index queries

    /// Returns the total balance and received balance of the PQ coins locked to `keys` in the
    /// finalized chain.
    ///
    /// If none of the keys has a balance, returns zeroes.
    ///
    /// # Correctness
    ///
    /// Callers should apply the non-finalized balance change for `keys` to the returned
    /// balance, as for [`Self::partial_finalized_transparent_balance`].
    pub fn partial_finalized_pq_balance(
        &self,
        keys: &HashSet<transparent::PqLock>,
    ) -> (Amount<NonNegative>, u64) {
        sum_balances(keys.iter().filter_map(|key| self.pq_key_balance(key)))
    }

    /// Returns the unspent PQ outputs locked to `keys` in the finalized chain
    /// `query_height_range`, at most `limit` of them in total, the first in chain order.
    ///
    /// # Correctness
    ///
    /// Callers should apply the non-finalized UTXO changes for `keys` to the returned UTXOs,
    /// as for [`Self::partial_finalized_address_utxos`].
    pub fn partial_finalized_pq_key_utxos(
        &self,
        keys: &HashSet<transparent::PqLock>,
        query_height_range: RangeInclusive<Height>,
        limit: Option<usize>,
    ) -> BTreeMap<OutputLocation, transparent::PqOutput> {
        // Truncate the locations before looking up outputs, so the lookups are bounded by
        // `limit` across all keys.
        let mut output_locations = BTreeSet::new();
        for key in keys {
            output_locations.extend(self.pq_key_unspent_output_locations(
                key,
                query_height_range.clone(),
                limit,
            ));
            truncate_to_limit(&mut output_locations, limit);
        }

        self.pq_outputs_by_locations(output_locations)
    }

    /// Returns the IDs of the transactions that send to or spend from `keys`, in the finalized
    /// chain `query_height_range`, at most `limit` of them in total, the first in chain order.
    ///
    /// # Correctness
    ///
    /// Callers should combine the non-finalized transactions for `keys` with the returned
    /// transactions, as for [`Self::partial_finalized_transparent_tx_ids`].
    pub fn partial_finalized_pq_tx_ids(
        &self,
        keys: &HashSet<transparent::PqLock>,
        query_height_range: RangeInclusive<Height>,
        limit: Option<usize>,
    ) -> BTreeMap<TransactionLocation, transaction::Hash> {
        // Truncate the locations before looking up hashes, so the lookups are bounded by
        // `limit` across all keys.
        let mut transaction_locations = BTreeSet::new();
        for key in keys {
            transaction_locations.extend(self.pq_key_tx_locations(
                key,
                query_height_range.clone(),
                limit,
            ));
            truncate_to_limit(&mut transaction_locations, limit);
        }

        self.tx_ids_by_locations(transaction_locations)
    }

    /// Returns the finalized balances of the keys of the PQ coins in `new_outputs` and
    /// `spent_utxos`, before the block that creates and spends them.
    ///
    /// Like the address balances of a block write, the result holds full balances to insert
    /// once the format upgrades finish, and balance changes to merge before then.
    pub(crate) fn pq_key_balances_before_block<'u>(
        &self,
        new_outputs: impl IntoIterator<Item = &'u transparent::Utxo>,
        spent_utxos: impl IntoIterator<Item = &'u transparent::Utxo>,
    ) -> PqKeyBalanceLocationUpdates {
        let changed_keys: HashSet<transparent::PqLock> = new_outputs
            .into_iter()
            .chain(spent_utxos)
            .filter_map(|utxo| utxo.pq_lock.as_deref().copied())
            .collect();

        if self.finished_format_upgrades() {
            PqKeyBalanceLocationUpdates::Insert(
                changed_keys
                    .into_iter()
                    .filter_map(|key| Some((key, self.pq_key_balance_location(&key)?)))
                    .collect(),
            )
        } else {
            PqKeyBalanceLocationUpdates::Merge(
                changed_keys
                    .into_iter()
                    .filter_map(|key| {
                        Some((key, self.pq_key_balance_location(&key)?.into_new_change()))
                    })
                    .collect(),
            )
        }
    }
}

impl DiskWriteBatch {
    /// Prepare a database batch with the PQ key index changes of the block at `height`, and
    /// return it without writing anything.
    ///
    /// The batch credits the key of each new PQ output, and debits the key of each PQ coin the
    /// block spends. It links each key to its unspent outputs, and to the transactions that send
    /// to or spend from it. The links go in the address location column families. The
    /// transparent batch writes the coins themselves.
    ///
    /// `key_balances` must hold the balance of each key that the block changes, before the
    /// block (see [`ZebraDb::pq_key_balances_before_block`]).
    #[allow(clippy::too_many_arguments, clippy::unwrap_in_result)]
    pub(crate) fn prepare_pq_key_index_batch(
        &mut self,
        db: &DiskDb,
        height: Height,
        transactions: &[Arc<Transaction>],
        new_outputs_by_out_loc: &BTreeMap<OutputLocation, transparent::Utxo>,
        spent_utxos_by_outpoint: &HashMap<transparent::OutPoint, transparent::Utxo>,
        spent_utxos_by_out_loc: &BTreeMap<OutputLocation, transparent::Utxo>,
        mut key_balances: PqKeyBalanceLocationUpdates,
    ) {
        // Debit before credit, transaction by transaction.
        Self::prepare_pq_key_balance_updates(
            height,
            transactions,
            spent_utxos_by_outpoint,
            &mut key_balances,
        );

        let key_location = |key: &transparent::PqLock| match &key_balances {
            PqKeyBalanceLocationUpdates::Merge(balance_changes) => balance_changes
                .get(key)
                .expect("the balance pass adds every key the block changes")
                .address_location(),
            PqKeyBalanceLocationUpdates::Insert(balances) => balances
                .get(key)
                .expect("the balance pass adds every key the block changes")
                .address_location(),
        };

        let utxo_loc_by_transparent_addr_loc =
            db.cf_handle("utxo_loc_by_transparent_addr_loc").unwrap();
        let tx_loc_by_transparent_addr_loc =
            db.cf_handle("tx_loc_by_transparent_addr_loc").unwrap();

        // Link each key to its new outputs, and to the transactions that create them. Insert
        // before the spends below delete, so a coin created and spent in this block ends
        // deleted.
        for (output_location, utxo) in new_outputs_by_out_loc {
            let Some(key) = utxo.pq_lock.as_deref() else {
                continue;
            };
            let key_location = key_location(key);

            self.zs_insert(
                &utxo_loc_by_transparent_addr_loc,
                AddressUnspentOutput::new(key_location, *output_location),
                (),
            );
            // Unlike the output link, this link is never deleted.
            self.zs_insert(
                &tx_loc_by_transparent_addr_loc,
                AddressTransaction::new(key_location, output_location.transaction_location()),
                (),
            );
        }

        // Unlink each key from its spent outputs.
        for (output_location, utxo) in spent_utxos_by_out_loc {
            let Some(key) = utxo.pq_lock.as_deref() else {
                continue;
            };

            self.zs_delete(
                &utxo_loc_by_transparent_addr_loc,
                AddressUnspentOutput::new(key_location(key), *output_location),
            );
        }

        // Link each key to the transactions that spend from it.
        for (tx_index, transaction) in transactions.iter().enumerate() {
            let spending_tx_location = TransactionLocation::from_usize(height, tx_index);

            for input in transaction.pq_inputs() {
                let key = spent_pq_coin(spent_utxos_by_outpoint, &input.outpoint).lock;

                self.zs_insert(
                    &tx_loc_by_transparent_addr_loc,
                    AddressTransaction::new(key_location(&key), spending_tx_location),
                    (),
                );
            }
        }

        // Write the changed balances. The batch only inserts or merges balance rows, and never
        // deletes one.
        let balance_by_pq_key = db.cf_handle(BALANCE_BY_PQ_KEY).unwrap();
        match key_balances {
            PqKeyBalanceLocationUpdates::Merge(balance_changes) => {
                for (key, balance_change) in balance_changes {
                    self.zs_merge(&balance_by_pq_key, key, balance_change);
                }
            }
            PqKeyBalanceLocationUpdates::Insert(balances) => {
                for (key, balance) in balances {
                    self.zs_insert(&balance_by_pq_key, key, balance);
                }
            }
        }
    }

    /// Update `key_balances` in memory for the PQ transfers in `transactions`, in block order,
    /// debiting the keys of each transaction's spent PQ coins before crediting the keys of its
    /// PQ outputs.
    ///
    /// This copies [`Self::prepare_transparent_address_balance_updates`], so every
    /// intermediate key balance stays inside the [`Amount`] constraint of the
    /// `key_balances` variant.
    fn prepare_pq_key_balance_updates(
        height: Height,
        transactions: &[Arc<Transaction>],
        spent_utxos_by_outpoint: &HashMap<transparent::OutPoint, transparent::Utxo>,
        key_balances: &mut PqKeyBalanceLocationUpdates,
    ) {
        fn update_per_tx<
            C: Constraint + Copy + std::fmt::Debug,
            T: std::ops::DerefMut<Target = AddressBalanceLocationInner<C>>
                + From<AddressBalanceLocationInner<C>>,
        >(
            key_locs: &mut HashMap<transparent::PqLock, T>,
            height: Height,
            transactions: &[Arc<Transaction>],
            spent_utxos_by_outpoint: &HashMap<transparent::OutPoint, transparent::Utxo>,
        ) {
            for (tx_index, transaction) in transactions.iter().enumerate() {
                // Debit the keys of the spent PQ coins first.
                for input in transaction.pq_inputs() {
                    let spent = spent_pq_coin(spent_utxos_by_outpoint, &input.outpoint);

                    key_locs
                        .get_mut(&spent.lock)
                        .expect("the key of a spent PQ coin already has a balance")
                        .spend_value(spent.value())
                        .expect("balance underflow already checked");
                }

                // Then credit the keys of the PQ outputs, which follow the legacy outputs.
                let legacy_output_count = transaction
                    .transparent_bundle()
                    .map_or(0, |bundle| bundle.vout().len());
                for (pq_index, output) in transaction.pq_outputs().iter().enumerate() {
                    let new_output_location = OutputLocation::from_usize(
                        height,
                        tx_index,
                        legacy_output_count + pq_index,
                    );

                    key_locs
                        .entry(output.lock)
                        .or_insert_with(|| {
                            AddressBalanceLocationInner::new(new_output_location).into()
                        })
                        .receive_value(output.value())
                        .expect("balance overflow already checked");
                }
            }
        }

        match key_balances {
            PqKeyBalanceLocationUpdates::Merge(balance_changes) => update_per_tx(
                balance_changes,
                height,
                transactions,
                spent_utxos_by_outpoint,
            ),
            PqKeyBalanceLocationUpdates::Insert(balances) => {
                update_per_tx(balances, height, transactions, spent_utxos_by_outpoint)
            }
        }
    }
}

/// Returns the PQ coin that a PQ input spending `outpoint` spends.
fn spent_pq_coin(
    spent_utxos_by_outpoint: &HashMap<transparent::OutPoint, transparent::Utxo>,
    outpoint: &transparent::OutPoint,
) -> transparent::PqOutput {
    spent_utxos_by_outpoint
        .get(outpoint)
        .expect("spent outpoint must already be resolved")
        .pq_output()
        .expect("the UTXO check refuses a PQ input that spends a legacy coin")
}
