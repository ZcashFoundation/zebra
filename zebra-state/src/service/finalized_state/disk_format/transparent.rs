//! Transparent transfer serialization formats for finalized data.
//!
//! # Correctness
//!
//! [`crate::constants::state_database_format_version_in_code()`] must be incremented
//! each time the database format (column, serialization, etc) changes.

use std::{cmp::max, collections::HashMap, fmt::Debug};

use zebra_chain::{
    amount::{self, Amount, Constraint, NegativeAllowed, NonNegative},
    block::Height,
    parameters::NetworkKind,
    serialization::{ZcashDeserializeInto, ZcashSerialize},
    transparent::{self, Address::*, OutputIndex},
};

use crate::service::finalized_state::disk_format::{
    block::{TransactionIndex, TransactionLocation, TRANSACTION_LOCATION_DISK_BYTES},
    expand_zero_be_bytes, truncate_zero_be_bytes, FromDisk, IntoDisk,
};

#[cfg(any(test, feature = "proptest-impl"))]
use proptest_derive::Arbitrary;

/// Transparent balances are stored as an 8 byte integer on disk.
pub const BALANCE_DISK_BYTES: usize = 8;

/// [`OutputIndex`]es are stored as 3 bytes on disk.
///
/// This reduces database size and increases lookup performance.
pub const OUTPUT_INDEX_DISK_BYTES: usize = 3;

/// The maximum value of an on-disk serialized [`OutputIndex`].
///
/// This allows us to store [`OutputLocation`]s in
/// 8 bytes, which makes database searches more efficient.
///
/// # Consensus
///
/// This output index is impossible with the current 2 MB block size limit.
///
/// Since Zebra only stores fully verified blocks on disk, blocks with larger indexes
/// are rejected before reaching the database.
pub const MAX_ON_DISK_OUTPUT_INDEX: OutputIndex =
    OutputIndex::from_index((1 << (OUTPUT_INDEX_DISK_BYTES * 8)) - 1);

/// [`OutputLocation`]s are stored as a 3 byte height, 2 byte transaction index,
/// and 3 byte output index on disk.
///
/// This reduces database size and increases lookup performance.
pub const OUTPUT_LOCATION_DISK_BYTES: usize =
    TRANSACTION_LOCATION_DISK_BYTES + OUTPUT_INDEX_DISK_BYTES;

// Transparent types

/// A transparent output's location in the chain, by block height and transaction index.
///
/// [`OutputLocation`]s are sorted in increasing chain order, by height, transaction index,
/// and output index.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[cfg_attr(
    any(test, feature = "proptest-impl"),
    derive(Arbitrary, serde::Serialize, serde::Deserialize)
)]
pub struct OutputLocation {
    /// The location of the transparent input's transaction.
    transaction_location: TransactionLocation,

    /// The index of the transparent output in its transaction.
    output_index: OutputIndex,
}

impl OutputLocation {
    /// Creates an output location from a block height, and `usize` transaction and output indexes.
    #[allow(dead_code)]
    pub fn from_usize(
        height: Height,
        transaction_index: usize,
        output_index: usize,
    ) -> OutputLocation {
        OutputLocation {
            transaction_location: TransactionLocation::from_usize(height, transaction_index),
            output_index: OutputIndex::from_usize(output_index),
        }
    }

    /// Creates an output location from an [`transparent::OutPoint`],
    /// and the [`TransactionLocation`] of its transaction.
    ///
    /// The [`TransactionLocation`] is provided separately,
    /// because the lookup is a database operation.
    pub fn from_outpoint(
        transaction_location: TransactionLocation,
        outpoint: &transparent::OutPoint,
    ) -> OutputLocation {
        OutputLocation::from_output_index(transaction_location, outpoint.index)
    }

    /// Creates an output location from a [`TransactionLocation`] and a `u32` output index.
    ///
    /// Output indexes are serialized to `u32` in the Zcash consensus-critical transaction format.
    pub fn from_output_index(
        transaction_location: TransactionLocation,
        output_index: u32,
    ) -> OutputLocation {
        OutputLocation {
            transaction_location,
            output_index: OutputIndex::from_index(output_index),
        }
    }

    /// Returns the height of this [`transparent::Output`].
    pub fn height(&self) -> Height {
        self.transaction_location.height
    }

    /// Returns the transaction index of this [`transparent::Output`].
    pub fn transaction_index(&self) -> TransactionIndex {
        self.transaction_location.index
    }

    /// Returns the output index of this [`transparent::Output`].
    pub fn output_index(&self) -> OutputIndex {
        self.output_index
    }

    /// Returns the location of the transaction for this [`transparent::Output`].
    pub fn transaction_location(&self) -> TransactionLocation {
        self.transaction_location
    }

    /// Allows tests to set the height of this output location.
    #[cfg(any(test, feature = "proptest-impl"))]
    #[allow(dead_code)]
    pub fn height_mut(&mut self) -> &mut Height {
        &mut self.transaction_location.height
    }
}

/// The location of the first [`transparent::Output`] sent to an address.
///
/// The address location stays the same, even if the corresponding output
/// has been spent.
///
/// The first output location is used to represent the address in the database,
/// because output locations are significantly smaller than addresses.
///
/// TODO: make this a different type to OutputLocation?
///       derive IntoDisk and FromDisk?
pub type AddressLocation = OutputLocation;

/// The inner type of [`AddressBalanceLocation`] and [`AddressBalanceLocationChange`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[cfg_attr(
    any(test, feature = "proptest-impl"),
    derive(Arbitrary, serde::Serialize, serde::Deserialize),
    serde(bound = "C: Constraint + Clone")
)]
pub struct AddressBalanceLocationInner<C: Constraint + Copy + std::fmt::Debug> {
    /// The total balance of all UTXOs sent to an address.
    balance: Amount<C>,

    /// The total balance of all spent and unspent outputs sent to an address.
    received: u64,

    /// The location of the first [`transparent::Output`] sent to an address.
    location: AddressLocation,
}

impl<C: Constraint + Copy + std::fmt::Debug> AddressBalanceLocationInner<C> {
    /// Creates a new [`AddressBalanceLocationInner`] from the location of
    /// the first [`transparent::Output`] sent to an address.
    ///
    /// The returned value has a zero initial balance and received balance.
    pub(crate) fn new(first_output: OutputLocation) -> Self {
        Self {
            balance: Amount::zero(),
            received: 0,
            location: first_output,
        }
    }

    /// Returns the current balance for the address.
    pub fn balance(&self) -> Amount<C> {
        self.balance
    }

    /// Returns the current received balance for the address.
    pub fn received(&self) -> u64 {
        self.received
    }

    /// Returns a mutable reference to the current balance for the address.
    pub fn balance_mut(&mut self) -> &mut Amount<C> {
        &mut self.balance
    }

    /// Returns a mutable reference to the current received balance for the address.
    pub fn received_mut(&mut self) -> &mut u64 {
        &mut self.received
    }

    /// Returns the location of the first [`transparent::Output`] sent to an address.
    pub fn address_location(&self) -> AddressLocation {
        self.location
    }

    /// Allows tests to set the height of the address location.
    #[cfg(any(test, feature = "proptest-impl"))]
    #[allow(dead_code)]
    pub fn height_mut(&mut self) -> &mut Height {
        &mut self.location.transaction_location.height
    }

    /// Updates the current balance by adding the supplied output's value.
    pub fn receive_output(
        &mut self,
        unspent_output: &transparent::Output,
    ) -> Result<(), amount::Error> {
        self.receive_value(unspent_output.value())
    }

    /// Updates the current balance and received balance by adding `value`.
    #[allow(clippy::unwrap_in_result)]
    pub fn receive_value(&mut self, value: Amount<NonNegative>) -> Result<(), amount::Error> {
        self.balance = (self.balance.zatoshis().checked_add(value.zatoshis()))
            .expect("ops handling taddr balances must not overflow")
            .try_into()?;
        self.received = self.received.saturating_add(value.into());
        Ok(())
    }

    /// Updates the current balance by subtracting the supplied output's value.
    pub fn spend_output(
        &mut self,
        spent_output: &transparent::Output,
    ) -> Result<(), amount::Error> {
        self.spend_value(spent_output.value())
    }

    /// Updates the current balance by subtracting `value`.
    #[allow(clippy::unwrap_in_result)]
    pub fn spend_value(&mut self, value: Amount<NonNegative>) -> Result<(), amount::Error> {
        self.balance = (self.balance.zatoshis().checked_sub(value.zatoshis()))
            .expect("ops handling taddr balances must not underflow")
            .try_into()?;

        Ok(())
    }
}

impl<C: Constraint + Copy + std::fmt::Debug> std::ops::Add for AddressBalanceLocationInner<C> {
    type Output = Result<Self, amount::Error>;

    fn add(self, rhs: Self) -> Self::Output {
        Ok(AddressBalanceLocationInner {
            balance: (self.balance + rhs.balance)?,
            received: self.received.saturating_add(rhs.received),
            // Keep in mind that `AddressBalanceLocationChange` reuses this type
            // (AddressBalanceLocationInner) and this addition method. The
            // `block_info_and_address_received` database upgrade uses the
            // usize::MAX dummy location value returned from
            // `AddressBalanceLocationChange::empty()`. Therefore, when adding,
            // we should ignore these dummy values. Using `min` achieves this.
            // It is also possible that two dummy-location balance changes are
            // added, and `min` will correctly keep the same dummy value. The
            // reason we haven't used zero as a dummy value and `max()` here is
            // because we use the minimum UTXO location as the canonical
            // location for an address; and using `min()` will work if a
            // non-canonical location is added.
            location: self.location.min(rhs.location),
        })
    }
}

impl From<AddressBalanceLocationInner<NonNegative>> for AddressBalanceLocation {
    fn from(value: AddressBalanceLocationInner<NonNegative>) -> Self {
        Self(value)
    }
}

impl From<AddressBalanceLocationInner<NegativeAllowed>> for AddressBalanceLocationChange {
    fn from(value: AddressBalanceLocationInner<NegativeAllowed>) -> Self {
        Self(value)
    }
}

/// Represents a change in the [`AddressBalanceLocation`] of a transparent address
/// in the finalized state.
pub struct AddressBalanceLocationChange(AddressBalanceLocationInner<NegativeAllowed>);

/// Represents a set of updates to address balance locations in the database.
pub enum AddressBalanceLocationUpdates {
    /// A set of [`AddressBalanceLocationChange`]s that should be merged into the existing values in the database.
    Merge(HashMap<transparent::Address, AddressBalanceLocationChange>),
    /// A set of full [`AddressBalanceLocation`]s that should be inserted as the new values in the database.
    Insert(HashMap<transparent::Address, AddressBalanceLocation>),
}

/// The full balance locations of post-quantum (PQ) lookup keys, to insert as the new values in
/// the database.
///
/// Unlike address balances, PQ key balances are never merged. No format upgrade writes them, so
/// a block write is their only writer.
pub type PqKeyBalanceLocationUpdates = HashMap<transparent::PqLock, AddressBalanceLocation>;

impl From<HashMap<transparent::Address, AddressBalanceLocation>> for AddressBalanceLocationUpdates {
    fn from(value: HashMap<transparent::Address, AddressBalanceLocation>) -> Self {
        Self::Insert(value)
    }
}

impl From<HashMap<transparent::Address, AddressBalanceLocationChange>>
    for AddressBalanceLocationUpdates
{
    fn from(value: HashMap<transparent::Address, AddressBalanceLocationChange>) -> Self {
        Self::Merge(value)
    }
}

impl AddressBalanceLocationChange {
    /// Creates a new [`AddressBalanceLocationChange`].
    ///
    /// See [`AddressBalanceLocationInner::new`] for more details.
    pub fn new(location: AddressLocation) -> Self {
        Self(AddressBalanceLocationInner::new(location))
    }
}

impl std::ops::Deref for AddressBalanceLocationChange {
    type Target = AddressBalanceLocationInner<NegativeAllowed>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for AddressBalanceLocationChange {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl std::ops::Add for AddressBalanceLocationChange {
    type Output = Result<Self, amount::Error>;

    fn add(self, rhs: Self) -> Self::Output {
        (self.0 + rhs.0).map(Self)
    }
}

/// Data which Zebra indexes for each [`transparent::Address`].
///
/// Currently, Zebra tracks this data 1:1 for each address:
/// - the balance [`Amount`] for a transparent address, and
/// - the [`AddressLocation`] for the first [`transparent::Output`] sent to that address
///   (regardless of whether that output is spent or unspent).
///
/// All other address data is tracked multiple times for each address
/// (UTXOs and transactions).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[cfg_attr(
    any(test, feature = "proptest-impl"),
    derive(Arbitrary, serde::Serialize, serde::Deserialize)
)]
pub struct AddressBalanceLocation(AddressBalanceLocationInner<NonNegative>);

impl AddressBalanceLocation {
    /// Creates a new [`AddressBalanceLocation`].
    ///
    /// See [`AddressBalanceLocationInner::new`] for more details.
    pub fn new(first_output: OutputLocation) -> Self {
        Self(AddressBalanceLocationInner::new(first_output))
    }

    /// Consumes self and returns a new [`AddressBalanceLocationChange`] with
    /// a zero balance, zero received balance, and the `location` of `self`.
    pub fn into_new_change(self) -> AddressBalanceLocationChange {
        AddressBalanceLocationChange::new(self.location)
    }
}

impl std::ops::Deref for AddressBalanceLocation {
    type Target = AddressBalanceLocationInner<NonNegative>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for AddressBalanceLocation {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl std::ops::Add for AddressBalanceLocation {
    type Output = Result<Self, amount::Error>;

    fn add(self, rhs: Self) -> Self::Output {
        (self.0 + rhs.0).map(Self)
    }
}

/// A single unspent output for a [`transparent::Address`].
///
/// We store both the address location key and unspend output location value
/// in the RocksDB column family key. This improves insert and delete performance.
///
/// This requires 8 extra bytes for each unspent output,
/// because we repeat the key for each value.
/// But RocksDB compression reduces the duplicate data size on disk.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[cfg_attr(
    any(test, feature = "proptest-impl"),
    derive(Arbitrary, serde::Serialize, serde::Deserialize)
)]
pub struct AddressUnspentOutput {
    /// The location of the first [`transparent::Output`] sent to the address in `output`.
    address_location: AddressLocation,

    /// The location of this unspent output.
    unspent_output_location: OutputLocation,
}

impl AddressUnspentOutput {
    /// Create a new [`AddressUnspentOutput`] from an address location,
    /// and an unspent output location.
    pub fn new(
        address_location: AddressLocation,
        unspent_output_location: OutputLocation,
    ) -> AddressUnspentOutput {
        AddressUnspentOutput {
            address_location,
            unspent_output_location,
        }
    }

    /// Create a range of [`AddressUnspentOutput`]s which covers the unspent outputs of the
    /// supplied address in `query`. Starts at the first UTXO, or at the `query` start height,
    /// whichever is greater. Ends at the maximum possible output index for the end height.
    ///
    /// Used to look up unspent outputs with [`DiskDb::zs_forward_range_iter`][1].
    ///
    /// The output locations in the:
    /// - start bound might be invalid, if it is based on the `query` start height.
    /// - end bound will always be invalid.
    ///
    /// But this is not an issue, since [`DiskDb::zs_forward_range_iter`][1] will fetch all existing
    /// (valid) values in the range.
    ///
    /// [1]: super::super::disk_db::DiskDb
    pub fn address_iterator_range(
        address_location: AddressLocation,
        query: std::ops::RangeInclusive<Height>,
    ) -> std::ops::RangeInclusive<AddressUnspentOutput> {
        // The address location is the output location of the first UTXO sent to the address,
        // so no unspent output can be before it.
        let first_utxo_location = address_location;

        // Iterating from the start height to the end height filters out outputs that aren't needed.
        let query_start_location = OutputLocation::from_output_index(
            TransactionLocation::from_index(*query.start(), 0),
            0,
        );
        let query_end_location = OutputLocation::from_output_index(
            TransactionLocation::from_index(*query.end(), u16::MAX),
            u32::MAX,
        );

        let addr_out = |out_loc| AddressUnspentOutput::new(address_location, out_loc);

        addr_out(max(first_utxo_location, query_start_location))..=addr_out(query_end_location)
    }

    /// The location of the first [`transparent::Output`] sent to the address of this output.
    ///
    /// This can be used to look up the address.
    pub fn address_location(&self) -> AddressLocation {
        self.address_location
    }

    /// The location of this unspent output.
    pub fn unspent_output_location(&self) -> OutputLocation {
        self.unspent_output_location
    }

    /// Allows tests to modify the address location.
    #[cfg(any(test, feature = "proptest-impl"))]
    #[allow(dead_code)]
    pub fn address_location_mut(&mut self) -> &mut AddressLocation {
        &mut self.address_location
    }

    /// Allows tests to modify the unspent output location.
    #[cfg(any(test, feature = "proptest-impl"))]
    #[allow(dead_code)]
    pub fn unspent_output_location_mut(&mut self) -> &mut OutputLocation {
        &mut self.unspent_output_location
    }
}

/// A single transaction sent to a [`transparent::Address`].
///
/// We store both the address location key and transaction location value
/// in the RocksDB column family key. This improves insert and delete performance.
///
/// This requires 8 extra bytes for each transaction location,
/// because we repeat the key for each value.
/// But RocksDB compression reduces the duplicate data size on disk.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[cfg_attr(
    any(test, feature = "proptest-impl"),
    derive(Arbitrary, serde::Serialize, serde::Deserialize)
)]
pub struct AddressTransaction {
    /// The location of the first [`transparent::Output`] sent to the address in `output`.
    address_location: AddressLocation,

    /// The location of the transaction sent to the address.
    transaction_location: TransactionLocation,
}

impl AddressTransaction {
    /// Create a new [`AddressTransaction`] from an address location,
    /// and a transaction location.
    pub fn new(
        address_location: AddressLocation,
        transaction_location: TransactionLocation,
    ) -> AddressTransaction {
        AddressTransaction {
            address_location,
            transaction_location,
        }
    }

    /// Create a range of [`AddressTransaction`]s which starts iteration for the supplied
    /// address. Starts at the first UTXO, or at the `query` start height, whichever is greater.
    /// Ends at the maximum possible transaction index for the end height.
    ///
    /// Used to look up transactions with [`DiskDb::zs_forward_range_iter`][1].
    ///
    /// The transaction locations in the:
    /// - start bound might be invalid, if it is based on the `query` start height.
    /// - end bound will always be invalid.
    ///
    /// But this is not an issue, since [`DiskDb::zs_forward_range_iter`][1] will fetch all existing
    /// (valid) values in the range.
    ///
    /// [1]: super::super::disk_db::DiskDb
    pub fn address_iterator_range(
        address_location: AddressLocation,
        query: std::ops::RangeInclusive<Height>,
    ) -> std::ops::RangeInclusive<AddressTransaction> {
        // Iterating from the lowest possible transaction location gets us the first transaction.
        //
        // The address location is the output location of the first UTXO sent to the address,
        // and addresses can not spend funds until they receive their first UTXO.
        let first_utxo_location = address_location.transaction_location();

        // Iterating from the start height to the end height filters out transactions that aren't needed.
        let query_start_location = TransactionLocation::from_index(*query.start(), 0);
        let query_end_location = TransactionLocation::from_index(*query.end(), u16::MAX);

        let addr_tx = |tx_loc| AddressTransaction::new(address_location, tx_loc);

        addr_tx(max(first_utxo_location, query_start_location))..=addr_tx(query_end_location)
    }

    /// Update the transaction location to the next possible transaction for the
    /// supplied address. Used to look up the next output with
    /// [`ReadDisk::zs_next_key_value_from`][1].
    ///
    /// The updated transaction location may be invalid, which is not an issue
    /// since [`ReadDisk::zs_next_key_value_from`][1] will fetch the next
    /// existing (valid) value.
    ///
    /// [1]: super::super::disk_db::ReadDisk::zs_next_key_value_from
    #[allow(dead_code)]
    pub fn address_iterator_next(&mut self) {
        // Iterating from the next possible output location gets us the next output,
        // even if it is in a later block or transaction.
        //
        // Consensus: the block size limit is 2MB, which is much lower than the index range.
        self.transaction_location.index.0 += 1;
    }

    /// The location of the first [`transparent::Output`] sent to the address of this output.
    ///
    /// This can be used to look up the address.
    pub fn address_location(&self) -> AddressLocation {
        self.address_location
    }

    /// The location of this transaction.
    pub fn transaction_location(&self) -> TransactionLocation {
        self.transaction_location
    }

    /// Allows tests to modify the address location.
    #[cfg(any(test, feature = "proptest-impl"))]
    #[allow(dead_code)]
    pub fn address_location_mut(&mut self) -> &mut AddressLocation {
        &mut self.address_location
    }

    /// Allows tests to modify the unspent output location.
    #[cfg(any(test, feature = "proptest-impl"))]
    #[allow(dead_code)]
    pub fn transaction_location_mut(&mut self) -> &mut TransactionLocation {
        &mut self.transaction_location
    }
}

// Transparent trait impls

/// Returns a byte representing the [`transparent::Address`] variant.
fn address_variant(address: &transparent::Address) -> u8 {
    use NetworkKind::*;
    // Return smaller values for more common variants.
    //
    // (This probably doesn't matter, but it might help slightly with data compression.)
    match (address.network_kind(), address) {
        (Mainnet, PayToPublicKeyHash { .. }) => 0,
        (Mainnet, PayToScriptHash { .. }) => 1,
        // There's no way to distinguish between Regtest and Testnet for encoded transparent addresses,
        // we can consider `Regtest` to use `Testnet` transparent addresses, so it's okay to use the `Testnet`
        // address variant for `Regtest` transparent addresses in the db format
        (Testnet | Regtest, PayToPublicKeyHash { .. }) => 2,
        (Testnet | Regtest, PayToScriptHash { .. }) => 3,
        // TEX address variants
        (Mainnet, Tex { .. }) => 4,
        (Testnet | Regtest, Tex { .. }) => 5,
    }
}

impl IntoDisk for transparent::Address {
    type Bytes = [u8; 21];

    fn as_bytes(&self) -> Self::Bytes {
        let variant_bytes = vec![address_variant(self)];
        let hash_bytes = self.hash_bytes().to_vec();

        [variant_bytes, hash_bytes].concat().try_into().unwrap()
    }
}

#[cfg(any(test, feature = "proptest-impl"))]
impl FromDisk for transparent::Address {
    fn from_bytes(disk_bytes: impl AsRef<[u8]>) -> Self {
        let (address_variant, hash_bytes) = disk_bytes.as_ref().split_at(1);

        let address_variant = address_variant[0];
        let hash_bytes = hash_bytes.try_into().unwrap();

        let network = if address_variant < 2 {
            NetworkKind::Mainnet
        } else {
            NetworkKind::Testnet
        };

        if address_variant % 2 == 0 {
            transparent::Address::from_pub_key_hash(network, hash_bytes)
        } else {
            transparent::Address::from_script_hash(network, hash_bytes)
        }
    }
}

/// A post-quantum (PQ) lock is stored as its 34-byte lookup key: format, scheme and commitment.
impl IntoDisk for transparent::PqLock {
    type Bytes = [u8; transparent::PQ_LOOKUP_KEY_BYTES];

    fn as_bytes(&self) -> Self::Bytes {
        self.lookup_key()
    }
}

#[cfg(any(test, feature = "proptest-impl"))]
impl FromDisk for transparent::PqLock {
    fn from_bytes(disk_bytes: impl AsRef<[u8]>) -> Self {
        let lookup_key = disk_bytes
            .as_ref()
            .try_into()
            .expect("stored PQ lookup keys are 34 bytes");

        stored_pq_lock(lookup_key)
    }
}

/// Returns the lock that a stored lookup key names, whether or not consensus rules define its
/// format and scheme pair.
///
/// A checkpointed block skips the rule that refuses an undefined pair, and a later network
/// upgrade can define another pair. Reading such a coin must not panic: spending it fails the
/// spend check instead.
fn stored_pq_lock(lookup_key: &[u8; transparent::PQ_LOOKUP_KEY_BYTES]) -> transparent::PqLock {
    let [format, scheme, commitment @ ..] = lookup_key;

    transparent::PqLock {
        format: transparent::PqFormat::from_u8(*format),
        scheme: transparent::PqScheme::from_u8(*scheme),
        commitment: *commitment,
    }
}

impl<C: Constraint> IntoDisk for Amount<C> {
    type Bytes = [u8; BALANCE_DISK_BYTES];

    fn as_bytes(&self) -> Self::Bytes {
        self.to_bytes()
    }
}

impl FromDisk for Amount<NonNegative> {
    fn from_bytes(bytes: impl AsRef<[u8]>) -> Self {
        let array = bytes.as_ref().try_into().unwrap();
        Amount::from_bytes(array).unwrap()
    }
}

impl IntoDisk for OutputIndex {
    type Bytes = [u8; OUTPUT_INDEX_DISK_BYTES];

    fn as_bytes(&self) -> Self::Bytes {
        let mem_bytes = self.index().to_be_bytes();

        let disk_bytes = truncate_zero_be_bytes(&mem_bytes, OUTPUT_INDEX_DISK_BYTES);

        match disk_bytes {
            Some(b) => b.try_into().unwrap(),
            // # Security
            //
            // The RPC method or state query was given a transparent output index that is
            // impossible with the current block size limit of 2 MB. To save space in database
            // indexes, we don't support output indexes 2^24 and above.
            //
            // Instead,  we return an invalid database output index to the lookup code,
            // which can never be inserted into the database as part of a valid block.
            // So RPC methods will return an error or None.
            None => {
                #[cfg(test)]
                {
                    use zebra_chain::serialization::TrustedPreallocate;
                    assert!(
                        u64::from(MAX_ON_DISK_OUTPUT_INDEX.index())
                            > zebra_chain::transparent::Output::max_allocation(),
                        "increased block size requires database output index format change",
                    );
                }

                truncate_zero_be_bytes(
                    &MAX_ON_DISK_OUTPUT_INDEX.index().to_be_bytes(),
                    OUTPUT_INDEX_DISK_BYTES,
                )
                .expect("max on disk output index is valid")
                .try_into()
                .unwrap()
            }
        }
    }
}

impl FromDisk for OutputIndex {
    fn from_bytes(disk_bytes: impl AsRef<[u8]>) -> Self {
        const MEM_LEN: usize = size_of::<u32>();

        let mem_bytes = expand_zero_be_bytes::<MEM_LEN>(disk_bytes.as_ref());
        OutputIndex::from_index(u32::from_be_bytes(mem_bytes))
    }
}

impl IntoDisk for OutputLocation {
    type Bytes = [u8; OUTPUT_LOCATION_DISK_BYTES];

    fn as_bytes(&self) -> Self::Bytes {
        let transaction_location_bytes = self.transaction_location().as_bytes().to_vec();
        let output_index_bytes = self.output_index().as_bytes().to_vec();

        [transaction_location_bytes, output_index_bytes]
            .concat()
            .try_into()
            .unwrap()
    }
}

impl FromDisk for OutputLocation {
    fn from_bytes(disk_bytes: impl AsRef<[u8]>) -> Self {
        let (transaction_location_bytes, output_index_bytes) = disk_bytes
            .as_ref()
            .split_at(TRANSACTION_LOCATION_DISK_BYTES);

        let transaction_location = TransactionLocation::from_bytes(transaction_location_bytes);
        let output_index = OutputIndex::from_bytes(output_index_bytes);

        OutputLocation {
            transaction_location,
            output_index,
        }
    }
}

impl<C: Constraint + Copy + std::fmt::Debug> IntoDisk for AddressBalanceLocationInner<C> {
    type Bytes = [u8; BALANCE_DISK_BYTES + OUTPUT_LOCATION_DISK_BYTES + size_of::<u64>()];

    fn as_bytes(&self) -> Self::Bytes {
        let balance_bytes = self.balance().as_bytes().to_vec();
        let address_location_bytes = self.address_location().as_bytes().to_vec();
        let received_bytes = self.received().to_le_bytes().to_vec();

        [balance_bytes, address_location_bytes, received_bytes]
            .concat()
            .try_into()
            .unwrap()
    }
}

impl IntoDisk for AddressBalanceLocation {
    type Bytes = [u8; BALANCE_DISK_BYTES + OUTPUT_LOCATION_DISK_BYTES + size_of::<u64>()];

    fn as_bytes(&self) -> Self::Bytes {
        self.0.as_bytes()
    }
}

impl IntoDisk for AddressBalanceLocationChange {
    type Bytes = [u8; BALANCE_DISK_BYTES + OUTPUT_LOCATION_DISK_BYTES + size_of::<u64>()];

    fn as_bytes(&self) -> Self::Bytes {
        self.0.as_bytes()
    }
}

impl<C: Constraint + Copy + std::fmt::Debug> FromDisk for AddressBalanceLocationInner<C> {
    fn from_bytes(disk_bytes: impl AsRef<[u8]>) -> Self {
        let (balance_bytes, rest) = disk_bytes.as_ref().split_at(BALANCE_DISK_BYTES);
        let (address_location_bytes, rest) = rest.split_at(BALANCE_DISK_BYTES);
        let (received_bytes, _) = rest.split_at_checked(size_of::<u64>()).unwrap_or_default();

        let balance = Amount::from_bytes(balance_bytes.try_into().unwrap()).unwrap();
        let address_location = AddressLocation::from_bytes(address_location_bytes);
        // # Backwards Compatibility
        //
        // If the value is missing a `received` field, default to 0.
        let received = u64::from_le_bytes(received_bytes.try_into().unwrap_or_default());

        let mut address_balance_location = Self::new(address_location);
        *address_balance_location.balance_mut() = balance;
        *address_balance_location.received_mut() = received;

        address_balance_location
    }
}

impl FromDisk for AddressBalanceLocation {
    fn from_bytes(disk_bytes: impl AsRef<[u8]>) -> Self {
        Self(AddressBalanceLocationInner::from_bytes(disk_bytes))
    }
}

impl FromDisk for AddressBalanceLocationChange {
    fn from_bytes(disk_bytes: impl AsRef<[u8]>) -> Self {
        Self(AddressBalanceLocationInner::from_bytes(disk_bytes))
    }
}

impl IntoDisk for transparent::Output {
    type Bytes = Vec<u8>;

    fn as_bytes(&self) -> Self::Bytes {
        self.zcash_serialize_to_vec().unwrap()
    }
}

impl FromDisk for transparent::Output {
    fn from_bytes(bytes: impl AsRef<[u8]>) -> Self {
        bytes.as_ref().zcash_deserialize_into().unwrap()
    }
}

/// The bit of a stored coin's first eight bytes that marks a post-quantum (PQ) coin.
///
/// A legacy coin is stored as its [`transparent::Output`] encoding. Its first eight bytes are its
/// little-endian value, which is at most `MAX_MONEY`, so a legacy row never sets this bit.
const PQ_COIN_FLAG: u64 = 1 << 63;

/// The value of a `utxo_by_out_loc` row: an unspent output and, for a post-quantum (PQ) coin, its
/// lock.
///
/// A legacy coin keeps the encoding of earlier database versions, so existing rows need no
/// rewrite. A PQ coin is its value with [`PQ_COIN_FLAG`] set, as eight little-endian bytes, then
/// its 34-byte lookup key: format, scheme and commitment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredCoin {
    /// The output. For a PQ coin, it holds the coin's value and the
    /// [`transparent::PQ_COIN_LEGACY_SCRIPT`] placeholder.
    pub output: transparent::Output,

    /// The lock of a PQ coin, or `None` for a legacy coin.
    pub pq_lock: Option<transparent::PqLock>,
}

impl StoredCoin {
    /// Returns the coin as the UTXO that was created at `output_location`.
    pub fn into_ordered_utxo(self, output_location: OutputLocation) -> transparent::OrderedUtxo {
        let height = output_location.height();
        let tx_index_in_block = output_location.transaction_index().as_usize();

        match self.pq_lock {
            None => transparent::OrderedUtxo::new(self.output, height, tx_index_in_block),
            Some(lock) => transparent::OrderedUtxo::new_pq(
                transparent::PqOutput::new(self.output.value, lock),
                height,
                tx_index_in_block,
            ),
        }
    }
}

/// Returns the `utxo_by_out_loc` value of a coin with `output` and, for a PQ coin, `pq_lock`.
fn stored_coin_bytes(
    output: &transparent::Output,
    pq_lock: Option<&transparent::PqLock>,
) -> Vec<u8> {
    let Some(lock) = pq_lock else {
        return output.as_bytes();
    };

    let value = u64::from(output.value);
    assert_eq!(value & PQ_COIN_FLAG, 0, "values are at most MAX_MONEY");

    let mut bytes = (value | PQ_COIN_FLAG).to_le_bytes().to_vec();
    bytes.extend_from_slice(&lock.lookup_key());
    bytes
}

impl IntoDisk for StoredCoin {
    type Bytes = Vec<u8>;

    fn as_bytes(&self) -> Self::Bytes {
        stored_coin_bytes(&self.output, self.pq_lock.as_ref())
    }
}

/// Writes a UTXO as a [`StoredCoin`], without copying its output.
impl IntoDisk for transparent::Utxo {
    type Bytes = Vec<u8>;

    fn as_bytes(&self) -> Self::Bytes {
        stored_coin_bytes(&self.output, self.pq_lock.as_deref())
    }
}

impl FromDisk for StoredCoin {
    fn from_bytes(bytes: impl AsRef<[u8]>) -> Self {
        let bytes = bytes.as_ref();
        let (value, lookup_key) = bytes
            .split_first_chunk::<8>()
            .expect("a stored coin starts with an eight-byte value");
        let value = u64::from_le_bytes(*value);

        if value & PQ_COIN_FLAG == 0 {
            return Self {
                output: transparent::Output::from_bytes(bytes),
                pq_lock: None,
            };
        }

        let lookup_key = lookup_key
            .try_into()
            .expect("a stored PQ coin has a 34-byte lookup key");
        let lock = stored_pq_lock(lookup_key);
        let value = Amount::try_from(value & !PQ_COIN_FLAG).expect("stored values are valid");

        Self {
            output: transparent::Output::new(
                value,
                transparent::Script::new(&transparent::PQ_COIN_LEGACY_SCRIPT),
            ),
            pq_lock: Some(lock),
        }
    }
}

impl IntoDisk for AddressUnspentOutput {
    type Bytes = [u8; OUTPUT_LOCATION_DISK_BYTES + OUTPUT_LOCATION_DISK_BYTES];

    fn as_bytes(&self) -> Self::Bytes {
        let address_location_bytes = self.address_location().as_bytes();
        let unspent_output_location_bytes = self.unspent_output_location().as_bytes();

        [address_location_bytes, unspent_output_location_bytes]
            .concat()
            .try_into()
            .unwrap()
    }
}

impl FromDisk for AddressUnspentOutput {
    fn from_bytes(disk_bytes: impl AsRef<[u8]>) -> Self {
        let (address_location_bytes, unspent_output_location_bytes) =
            disk_bytes.as_ref().split_at(OUTPUT_LOCATION_DISK_BYTES);

        let address_location = AddressLocation::from_bytes(address_location_bytes);
        let unspent_output_location = AddressLocation::from_bytes(unspent_output_location_bytes);

        AddressUnspentOutput::new(address_location, unspent_output_location)
    }
}

impl IntoDisk for AddressTransaction {
    type Bytes = [u8; OUTPUT_LOCATION_DISK_BYTES + TRANSACTION_LOCATION_DISK_BYTES];

    fn as_bytes(&self) -> Self::Bytes {
        let address_location_bytes: [u8; OUTPUT_LOCATION_DISK_BYTES] =
            self.address_location().as_bytes();
        let transaction_location_bytes: [u8; TRANSACTION_LOCATION_DISK_BYTES] =
            self.transaction_location().as_bytes();

        address_location_bytes
            .iter()
            .copied()
            .chain(transaction_location_bytes.iter().copied())
            .collect::<Vec<u8>>()
            .try_into()
            .expect("concatenation of fixed-sized arrays should have the correct size")
    }
}

impl FromDisk for AddressTransaction {
    fn from_bytes(disk_bytes: impl AsRef<[u8]>) -> Self {
        let (address_location_bytes, transaction_location_bytes) =
            disk_bytes.as_ref().split_at(OUTPUT_LOCATION_DISK_BYTES);

        let address_location = AddressLocation::from_bytes(address_location_bytes);
        let transaction_location = TransactionLocation::from_bytes(transaction_location_bytes);

        AddressTransaction::new(address_location, transaction_location)
    }
}
