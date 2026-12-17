//! Transparent address and post-quantum (PQ) key indexes for non-finalized chains.
//!
//! Each block's address and key changes are built once, when a chain adds the block, and every
//! chain containing the block shares them. Chains keep these records by height, so forks, read
//! snapshots, and finalization never copy address or key histories.
//!
//! A PQ coin has no address, so it is indexed by the lookup key of its lock instead. The
//! finalized PQ key index explains why (`zebra_db::transparent::pq_index`).

use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
    sync::Arc,
};

use zebra_chain::{
    amount::{Amount, NegativeAllowed},
    parameters::Network,
    transaction, transparent,
};

use crate::{ContextuallyVerifiedBlock, OutputLocation, TransactionLocation};

/// The transparent transfers of one non-finalized block, by address and by PQ lookup key.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct BlockTransparentTransfers {
    /// The legacy coins this block creates and spends, by the address of each coin.
    by_address: HashMap<transparent::Address, AddressBlockTransfers>,

    /// The PQ coins this block creates and spends, by the lock of each coin.
    by_pq_key: HashMap<transparent::PqLock, AddressBlockTransfers>,
}

/// The transparent transfers of one address, or one PQ key, in one non-finalized block.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AddressBlockTransfers {
    /// The change this block makes to the address balance.
    balance: Amount<NegativeAllowed>,

    /// The total value of the outputs this block creates for the address, saturating at
    /// `u64::MAX` like the finalized index (#10556).
    received: u64,

    /// The outputs this block creates for the address, in chain order. They are shared with the
    /// block's output map.
    created: Vec<(OutputLocation, Arc<transparent::OrderedUtxo>)>,

    /// The locations of the address outputs this block spends, in chain order.
    spent: Vec<OutputLocation>,

    /// The transactions in this block that send to or spend from the address, in chain order.
    transactions: Vec<(TransactionLocation, transaction::Hash)>,
}

/// A key of a non-finalized transparent index: a transparent address, or a PQ lock.
pub(crate) trait TransferKey: Eq + Hash + Sized {
    /// Returns the transfers that `block` makes, by key.
    fn transfers_by_key(block: &BlockTransparentTransfers)
        -> &HashMap<Self, AddressBlockTransfers>;
}

impl TransferKey for transparent::Address {
    fn transfers_by_key(
        block: &BlockTransparentTransfers,
    ) -> &HashMap<Self, AddressBlockTransfers> {
        &block.by_address
    }
}

impl TransferKey for transparent::PqLock {
    fn transfers_by_key(
        block: &BlockTransparentTransfers,
    ) -> &HashMap<Self, AddressBlockTransfers> {
        &block.by_pq_key
    }
}

impl BlockTransparentTransfers {
    /// Builds the address and PQ key changes of `block`.
    ///
    /// # Panics
    ///
    /// If `block` is missing a created output, or outside tests, a spent output.
    pub(crate) fn new(block: &ContextuallyVerifiedBlock, network: &Network) -> Self {
        // Balances are summed in i128, so no partial sum can overflow, and the order of a
        // transaction's credits and debits does not change the result.
        let mut by_address: HashMap<transparent::Address, (i128, AddressBlockTransfers)> =
            HashMap::new();
        let mut by_pq_key: HashMap<transparent::PqLock, (i128, AddressBlockTransfers)> =
            HashMap::new();

        for (index, (transaction, hash)) in block
            .block
            .transactions
            .iter()
            .zip(block.transaction_hashes.iter())
            .enumerate()
        {
            let tx_location = TransactionLocation::from_usize(block.height, index);
            // PQ output `j` follows the legacy outputs, at output index `vout.len() + j`.
            let output_count = transaction
                .transparent_bundle()
                .map_or(0, |bundle| bundle.vout().len() + bundle.pq_outputs().len());
            for output_index in 0..output_count {
                let outpoint = transparent::OutPoint {
                    hash: *hash,
                    index: output_index.try_into().expect("valid indexes fit in u32"),
                };
                let utxo = block
                    .new_outputs
                    .get(&outpoint)
                    .expect("new_outputs contains all created UTXOs");

                // A PQ coin goes to the PQ key index. A legacy coin goes to the address index,
                // if its script has an address.
                let value = utxo.utxo.output.value();
                let (balance, transfers) = if let Some(key) = utxo.utxo.pq_lock.as_deref() {
                    key_entry(&mut by_pq_key, *key, tx_location, hash)
                } else if let Some(address) = utxo.utxo.output.address(network) {
                    key_entry(&mut by_address, address, tx_location, hash)
                } else {
                    continue;
                };
                *balance += i128::from(value.zatoshis());
                transfers.received = transfers.received.saturating_add(u64::from(value));
                transfers.created.push((
                    OutputLocation::from_outpoint(transaction_location(utxo), &outpoint),
                    utxo.clone(),
                ));
            }

            for spent_outpoint in transaction.spent_outpoints() {
                // TODO: fix tests to supply correct spent outputs, then turn this into an expect()
                let Some(spent_output) = block.spent_outputs.get(&spent_outpoint) else {
                    if !cfg!(test) {
                        panic!(
                            "unexpected missing spent output: all spent outputs must be indexed"
                        );
                    }
                    continue;
                };
                // A spent coin goes to the index of its recorded kind, like a created coin.
                let (balance, transfers) = if let Some(key) = spent_output.utxo.pq_lock.as_deref() {
                    key_entry(&mut by_pq_key, *key, tx_location, hash)
                } else if let Some(address) = spent_output.utxo.output.address(network) {
                    key_entry(&mut by_address, address, tx_location, hash)
                } else {
                    continue;
                };
                *balance -= i128::from(spent_output.utxo.output.value().zatoshis());
                transfers.spent.push(OutputLocation::from_outpoint(
                    transaction_location(spent_output),
                    &spent_outpoint,
                ));
            }
        }

        Self {
            by_address: finish_entries(by_address),
            by_pq_key: finish_entries(by_pq_key),
        }
    }

    /// Returns the transfers of each of `keys` that this block changes.
    pub(crate) fn for_keys<'a, K: TransferKey>(
        &'a self,
        keys: &'a HashSet<K>,
    ) -> impl Iterator<Item = &'a AddressBlockTransfers> + 'a {
        let by_key = K::transfers_by_key(self);

        // Look up whichever side is smaller.
        let (by_lookup, by_scan) = if keys.len() <= by_key.len() {
            (Some(keys), None)
        } else {
            (None, Some(keys))
        };

        let looked_up = by_lookup
            .into_iter()
            .flatten()
            .filter_map(|key| by_key.get(key));
        let scanned = by_scan.into_iter().flat_map(move |keys| {
            by_key
                .iter()
                .filter(move |(key, _)| keys.contains(*key))
                .map(|(_, transfers)| transfers)
        });

        looked_up.chain(scanned)
    }

    /// Returns the number of addresses this block changes.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.by_address.len()
    }

    /// Returns the transfers of `address` in this block, if it changes the address.
    #[cfg(test)]
    pub(crate) fn get(&self, address: &transparent::Address) -> Option<&AddressBlockTransfers> {
        self.by_address.get(address)
    }

    /// Returns the transfers of the PQ coins locked to `key` in this block, if it changes the key.
    #[cfg(test)]
    pub(crate) fn get_pq_key(&self, key: &transparent::PqLock) -> Option<&AddressBlockTransfers> {
        self.by_pq_key.get(key)
    }
}

/// Returns the balance accumulator and transfers of `key` in a block being indexed, recording
/// that the transaction at `tx_location` changes the key. A key is an address or a PQ lock.
fn key_entry<'a, K: Eq + Hash>(
    by_key: &'a mut HashMap<K, (i128, AddressBlockTransfers)>,
    key: K,
    tx_location: TransactionLocation,
    hash: &transaction::Hash,
) -> (&'a mut i128, &'a mut AddressBlockTransfers) {
    let (balance, transfers) = by_key.entry(key).or_insert_with(|| {
        (
            0,
            AddressBlockTransfers {
                balance: Amount::zero(),
                received: 0,
                created: Vec::new(),
                spent: Vec::new(),
                transactions: Vec::new(),
            },
        )
    });
    if transfers.transactions.last().map(|(location, _)| *location) != Some(tx_location) {
        transfers.transactions.push((tx_location, *hash));
    }
    (balance, transfers)
}

/// Returns the transfers of each key in a block being indexed, with their summed balances.
fn finish_entries<K: Eq + Hash>(
    by_key: HashMap<K, (i128, AddressBlockTransfers)>,
) -> HashMap<K, AddressBlockTransfers> {
    by_key
        .into_iter()
        .map(|(key, (balance, mut transfers))| {
            transfers.balance = Amount::try_from(balance)
                .expect("one block can't move more than the money supply for an address or key");
            transfers.spent.sort_unstable();
            (key, transfers)
        })
        .collect()
}

impl AddressBlockTransfers {
    /// Returns the change this block makes to the address balance.
    pub(crate) fn balance(&self) -> Amount<NegativeAllowed> {
        self.balance
    }

    /// Returns the total value of the outputs this block creates for the address.
    pub(crate) fn received(&self) -> u64 {
        self.received
    }

    /// Returns the outputs this block creates for the address, in chain order.
    pub(crate) fn created(&self) -> &[(OutputLocation, Arc<transparent::OrderedUtxo>)] {
        &self.created
    }

    /// Returns the locations of the address outputs this block spends, in chain order.
    pub(crate) fn spent(&self) -> &[OutputLocation] {
        &self.spent
    }

    /// Returns the transactions in this block that send to or spend from the address, in chain
    /// order.
    pub(crate) fn transactions(&self) -> &[(TransactionLocation, transaction::Hash)] {
        &self.transactions
    }
}

/// Returns the transaction location for an [`transparent::OrderedUtxo`].
pub fn transaction_location(ordered_utxo: &transparent::OrderedUtxo) -> TransactionLocation {
    TransactionLocation::from_usize(ordered_utxo.utxo.height, ordered_utxo.tx_index_in_block)
}

#[cfg(test)]
pub(in crate::service::non_finalized_state) mod tests;
