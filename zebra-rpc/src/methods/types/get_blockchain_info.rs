//! Types used in `getblockchaininfo` RPC method.

use std::{
    borrow::{Borrow, BorrowMut},
    fmt,
    iter::FusedIterator,
    ops::{Deref, DerefMut},
};

use derive_getters::Getters;
use derive_new::new;
use zebra_chain::{
    amount::{Amount, NegativeAllowed, NonNegative},
    value_balance::ValueBalance,
};

use zec::Zec;

use super::*;

/// Maximum number of value pool entries stored inline before spilling to the heap.
///
/// Covers Zebra's seven issued pools plus one additional pool without allocating
/// a separate heap buffer when constructing or decoding standard responses.
const INLINE_VALUE_POOLS: usize = 8;

// Inline storage intentionally avoids a heap allocation for standard pool counts;
// `Heap` is only the spillover fallback past `INLINE_VALUE_POOLS`.
#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
enum ValuePoolStorage {
    Inline {
        entries: [GetBlockchainInfoBalance; INLINE_VALUE_POOLS],
        len: usize,
    },
    Heap(Vec<GetBlockchainInfoBalance>),
}

/// Variable-length list of issued value pool entries in RPC wire order.
///
/// Stores up to eight pool entries inline so constructing Zebra's own responses
/// and decoding responses from older or current nodes require no extra heap buffer
/// allocation, while accepting responses of any length and preserving unfamiliar
/// pool IDs in order.
#[derive(Clone)]
pub struct BlockchainValuePoolBalances(ValuePoolStorage);

impl Default for BlockchainValuePoolBalances {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for BlockchainValuePoolBalances {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.as_slice()).finish()
    }
}

impl PartialEq for BlockchainValuePoolBalances {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for BlockchainValuePoolBalances {}

impl PartialEq<[GetBlockchainInfoBalance]> for BlockchainValuePoolBalances {
    fn eq(&self, other: &[GetBlockchainInfoBalance]) -> bool {
        self.as_slice() == other
    }
}

impl PartialEq<&[GetBlockchainInfoBalance]> for BlockchainValuePoolBalances {
    fn eq(&self, other: &&[GetBlockchainInfoBalance]) -> bool {
        self.as_slice() == *other
    }
}

impl PartialEq<Vec<GetBlockchainInfoBalance>> for BlockchainValuePoolBalances {
    fn eq(&self, other: &Vec<GetBlockchainInfoBalance>) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<const N: usize> PartialEq<[GetBlockchainInfoBalance; N]> for BlockchainValuePoolBalances {
    fn eq(&self, other: &[GetBlockchainInfoBalance; N]) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl BlockchainValuePoolBalances {
    /// Creates an empty list of value pool balances without heap allocation.
    pub fn new() -> Self {
        Self(ValuePoolStorage::Inline {
            entries: std::array::from_fn(|_| GetBlockchainInfoBalance::empty_slot()),
            len: 0,
        })
    }

    /// Returns the value pool entries as a slice in RPC wire order.
    pub fn as_slice(&self) -> &[GetBlockchainInfoBalance] {
        match &self.0 {
            ValuePoolStorage::Inline { entries, len } => &entries[..*len],
            ValuePoolStorage::Heap(entries) => entries.as_slice(),
        }
    }

    /// Returns the value pool entries as a mutable slice in RPC wire order.
    pub fn as_mut_slice(&mut self) -> &mut [GetBlockchainInfoBalance] {
        match &mut self.0 {
            ValuePoolStorage::Inline { entries, len } => &mut entries[..*len],
            ValuePoolStorage::Heap(entries) => entries.as_mut_slice(),
        }
    }

    /// Appends a value pool balance entry, preserving wire order.
    pub fn push(&mut self, entry: GetBlockchainInfoBalance) {
        match &mut self.0 {
            ValuePoolStorage::Inline { entries, len } if *len < INLINE_VALUE_POOLS => {
                entries[*len] = entry;
                *len += 1;
            }
            ValuePoolStorage::Inline { entries, len } => {
                let mut heap = Vec::with_capacity(INLINE_VALUE_POOLS * 2);
                for slot in &mut entries[..*len] {
                    heap.push(std::mem::replace(
                        slot,
                        GetBlockchainInfoBalance::empty_slot(),
                    ));
                }
                heap.push(entry);
                self.0 = ValuePoolStorage::Heap(heap);
            }
            ValuePoolStorage::Heap(entries) => entries.push(entry),
        }
    }

    /// Looks up a value pool entry by its wire `id` (for example, `"transparent"`,
    /// `"orchard"`, `"lockbox"`, `"ironwood"`, or `"fdldf"`).
    ///
    /// Returns `None` when the node did not report a pool with `id`, and `Some(entry)`
    /// when the pool was reported—even when its balance is zero—so callers can distinguish
    /// an absent pool from a reported zero balance (`entry.chain_value_zat().is_zero()`),
    /// and in verbose `getblock` responses can distinguish an omitted delta
    /// (`entry.value_delta_zat().is_none()`) from a known zero delta.
    pub fn pool(&self, id: &str) -> Option<&GetBlockchainInfoBalance> {
        self.as_slice().iter().find(|entry| entry.id() == id)
    }

    /// Converts this list into a [`Vec`], preserving wire order.
    pub fn into_vec(self) -> Vec<GetBlockchainInfoBalance> {
        match self.0 {
            ValuePoolStorage::Inline { entries, len } => entries.into_iter().take(len).collect(),
            ValuePoolStorage::Heap(entries) => entries,
        }
    }
}

impl Deref for BlockchainValuePoolBalances {
    type Target = [GetBlockchainInfoBalance];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl DerefMut for BlockchainValuePoolBalances {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.as_mut_slice()
    }
}

impl AsRef<[GetBlockchainInfoBalance]> for BlockchainValuePoolBalances {
    fn as_ref(&self) -> &[GetBlockchainInfoBalance] {
        self.as_slice()
    }
}

impl AsMut<[GetBlockchainInfoBalance]> for BlockchainValuePoolBalances {
    fn as_mut(&mut self) -> &mut [GetBlockchainInfoBalance] {
        self.as_mut_slice()
    }
}

impl Borrow<[GetBlockchainInfoBalance]> for BlockchainValuePoolBalances {
    fn borrow(&self) -> &[GetBlockchainInfoBalance] {
        self.as_slice()
    }
}

impl BorrowMut<[GetBlockchainInfoBalance]> for BlockchainValuePoolBalances {
    fn borrow_mut(&mut self) -> &mut [GetBlockchainInfoBalance] {
        self.as_mut_slice()
    }
}

impl<const N: usize> From<[GetBlockchainInfoBalance; N]> for BlockchainValuePoolBalances {
    fn from(array: [GetBlockchainInfoBalance; N]) -> Self {
        if N <= INLINE_VALUE_POOLS {
            let mut iter = array.into_iter();
            let entries = std::array::from_fn(|_| {
                iter.next()
                    .unwrap_or_else(GetBlockchainInfoBalance::empty_slot)
            });
            Self(ValuePoolStorage::Inline { entries, len: N })
        } else {
            Self(ValuePoolStorage::Heap(Vec::from(array)))
        }
    }
}

impl From<Vec<GetBlockchainInfoBalance>> for BlockchainValuePoolBalances {
    fn from(entries: Vec<GetBlockchainInfoBalance>) -> Self {
        if entries.len() <= INLINE_VALUE_POOLS {
            entries.into_iter().collect()
        } else {
            Self(ValuePoolStorage::Heap(entries))
        }
    }
}

impl From<&[GetBlockchainInfoBalance]> for BlockchainValuePoolBalances {
    fn from(entries: &[GetBlockchainInfoBalance]) -> Self {
        entries.iter().cloned().collect()
    }
}

impl From<BlockchainValuePoolBalances> for Vec<GetBlockchainInfoBalance> {
    fn from(pools: BlockchainValuePoolBalances) -> Self {
        pools.into_vec()
    }
}

impl Extend<GetBlockchainInfoBalance> for BlockchainValuePoolBalances {
    fn extend<T: IntoIterator<Item = GetBlockchainInfoBalance>>(&mut self, iter: T) {
        for entry in iter {
            self.push(entry);
        }
    }
}

impl FromIterator<GetBlockchainInfoBalance> for BlockchainValuePoolBalances {
    fn from_iter<T: IntoIterator<Item = GetBlockchainInfoBalance>>(iter: T) -> Self {
        let mut pools = Self::new();
        pools.extend(iter);
        pools
    }
}

/// Owning iterator over [`BlockchainValuePoolBalances`].
#[derive(Clone, Debug)]
pub struct BlockchainValuePoolBalancesIter(ValuePoolIterInner);

// Inline iteration intentionally avoids a heap allocation to match `ValuePoolStorage::Inline`.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
enum ValuePoolIterInner {
    Inline(std::array::IntoIter<GetBlockchainInfoBalance, INLINE_VALUE_POOLS>),
    Heap(std::vec::IntoIter<GetBlockchainInfoBalance>),
}

impl Iterator for BlockchainValuePoolBalancesIter {
    type Item = GetBlockchainInfoBalance;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0 {
            ValuePoolIterInner::Inline(iter) => iter.next(),
            ValuePoolIterInner::Heap(iter) => iter.next(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match &self.0 {
            ValuePoolIterInner::Inline(iter) => iter.size_hint(),
            ValuePoolIterInner::Heap(iter) => iter.size_hint(),
        }
    }
}

impl DoubleEndedIterator for BlockchainValuePoolBalancesIter {
    fn next_back(&mut self) -> Option<Self::Item> {
        match &mut self.0 {
            ValuePoolIterInner::Inline(iter) => iter.next_back(),
            ValuePoolIterInner::Heap(iter) => iter.next_back(),
        }
    }
}

impl ExactSizeIterator for BlockchainValuePoolBalancesIter {
    fn len(&self) -> usize {
        match &self.0 {
            ValuePoolIterInner::Inline(iter) => iter.len(),
            ValuePoolIterInner::Heap(iter) => iter.len(),
        }
    }
}

impl FusedIterator for BlockchainValuePoolBalancesIter {}

impl IntoIterator for BlockchainValuePoolBalances {
    type Item = GetBlockchainInfoBalance;
    type IntoIter = BlockchainValuePoolBalancesIter;

    fn into_iter(self) -> Self::IntoIter {
        match self.0 {
            ValuePoolStorage::Inline { entries, len } => {
                let mut iter = entries.into_iter();
                for _ in len..INLINE_VALUE_POOLS {
                    let _ = iter.next_back();
                }
                BlockchainValuePoolBalancesIter(ValuePoolIterInner::Inline(iter))
            }
            ValuePoolStorage::Heap(entries) => {
                BlockchainValuePoolBalancesIter(ValuePoolIterInner::Heap(entries.into_iter()))
            }
        }
    }
}

impl<'a> IntoIterator for &'a BlockchainValuePoolBalances {
    type Item = &'a GetBlockchainInfoBalance;
    type IntoIter = std::slice::Iter<'a, GetBlockchainInfoBalance>;

    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter()
    }
}

impl<'a> IntoIterator for &'a mut BlockchainValuePoolBalances {
    type Item = &'a mut GetBlockchainInfoBalance;
    type IntoIter = std::slice::IterMut<'a, GetBlockchainInfoBalance>;

    fn into_iter(self) -> Self::IntoIter {
        self.as_mut_slice().iter_mut()
    }
}

impl serde::Serialize for BlockchainValuePoolBalances {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.as_slice().serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for BlockchainValuePoolBalances {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ValuePoolsVisitor;

        impl<'de> serde::de::Visitor<'de> for ValuePoolsVisitor {
            type Value = BlockchainValuePoolBalances;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a sequence of value pool balance objects")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut pools = BlockchainValuePoolBalances::new();
                while let Some(entry) = seq.next_element()? {
                    pools.push(entry);
                }
                Ok(pools)
            }
        }

        deserializer.deserialize_seq(ValuePoolsVisitor)
    }
}

impl crate::methods::GetBlockchainInfoResponse {
    /// Looks up a value pool entry in `valuePools` by its wire `id`.
    ///
    /// Returns `None` when the node did not report `id`, and `Some(entry)` when `id` is
    /// present—even when its balance is zero.
    pub fn value_pool(&self, id: &str) -> Option<&GetBlockchainInfoBalance> {
        self.value_pools().pool(id)
    }
}

impl crate::methods::BlockObject {
    /// Looks up a value pool entry in `valuePools` by its wire `id`.
    ///
    /// Returns `None` when `valuePools` was omitted from the block response or did not
    /// include `id`, and `Some(entry)` when `id` was reported. Use [`Self::value_pools`]
    /// to distinguish an omitted `valuePools` field (`None`) from a present pool list that
    /// omits `id`.
    pub fn value_pool(&self, id: &str) -> Option<&GetBlockchainInfoBalance> {
        self.value_pools().as_ref()?.pool(id)
    }
}

/// A value pool's balance in Zec and Zatoshis
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize, Getters, new)]
#[serde(rename_all = "camelCase")]
pub struct GetBlockchainInfoBalance {
    /// Name of the pool
    #[serde(skip_serializing_if = "String::is_empty", default)]
    id: String,
    /// Total amount in the pool, in ZEC
    #[getter(copy)]
    chain_value: Zec<NonNegative>,
    /// Total amount in the pool, in zatoshis
    #[getter(copy)]
    chain_value_zat: Amount<NonNegative>,
    /// Whether the value pool balance is being monitored.
    monitored: bool,
    /// Change to the amount in the pool produced by this block, in ZEC
    #[serde(skip_serializing_if = "Option::is_none", default)]
    #[getter(copy)]
    value_delta: Option<Zec<NegativeAllowed>>,
    /// Change to the amount in the pool produced by this block, in zatoshis
    #[serde(skip_serializing_if = "Option::is_none", default)]
    #[getter(copy)]
    value_delta_zat: Option<Amount>,
}

impl GetBlockchainInfoBalance {
    /// Zero-allocation placeholder used for unused inline slots in
    /// [`BlockchainValuePoolBalances`].
    fn empty_slot() -> Self {
        let zero = Amount::zero();
        Self {
            id: String::new(),
            chain_value: Zec::from(zero),
            chain_value_zat: zero,
            monitored: false,
            value_delta: None,
            value_delta_zat: None,
        }
    }

    /// Returns a list of [`GetBlockchainInfoBalance`]s converted from the default [`ValueBalance`].
    pub fn zero_pools() -> BlockchainValuePoolBalances {
        Self::value_pools(Default::default(), None)
    }

    /// Creates a new [`GetBlockchainInfoBalance`] from a pool name and its value balance
    /// and optionally with a delta value.
    pub(crate) fn new_internal(
        id: impl ToString,
        amount: Amount<NonNegative>,
        delta_amount: Option<Amount<NegativeAllowed>>,
    ) -> Self {
        Self {
            id: id.to_string(),
            chain_value: Zec::from(amount),
            chain_value_zat: amount,
            monitored: amount.zatoshis() != 0,
            value_delta: delta_amount.map(Zec::from),
            value_delta_zat: delta_amount,
        }
    }

    /// Creates a [`GetBlockchainInfoBalance`] for the transparent pool.
    pub fn transparent(
        amount: Amount<NonNegative>,
        delta: Option<Amount<NegativeAllowed>>,
    ) -> Self {
        Self::new_internal("transparent", amount, delta)
    }

    /// Creates a [`GetBlockchainInfoBalance`] for the Sprout pool.
    pub fn sprout(amount: Amount<NonNegative>, delta: Option<Amount<NegativeAllowed>>) -> Self {
        Self::new_internal("sprout", amount, delta)
    }

    /// Creates a [`GetBlockchainInfoBalance`] for the Sapling pool.
    pub fn sapling(amount: Amount<NonNegative>, delta: Option<Amount<NegativeAllowed>>) -> Self {
        Self::new_internal("sapling", amount, delta)
    }

    /// Creates a [`GetBlockchainInfoBalance`] for the Orchard pool.
    pub fn orchard(amount: Amount<NonNegative>, delta: Option<Amount<NegativeAllowed>>) -> Self {
        Self::new_internal("orchard", amount, delta)
    }

    /// Creates a [`GetBlockchainInfoBalance`] for the Lockbox pool.
    pub fn deferred(amount: Amount<NonNegative>, delta: Option<Amount<NegativeAllowed>>) -> Self {
        Self::new_internal("lockbox", amount, delta)
    }

    /// Creates a [`GetBlockchainInfoBalance`] for the Ironwood pool (NU6.3).
    pub fn ironwood(amount: Amount<NonNegative>, delta: Option<Amount<NegativeAllowed>>) -> Self {
        Self::new_internal("ironwood", amount, delta)
    }

    /// Creates a [`GetBlockchainInfoBalance`] for the FDLDF lockbox (NU8).
    pub fn fdldf(amount: Amount<NonNegative>, delta: Option<Amount<NegativeAllowed>>) -> Self {
        Self::new_internal("fdldf", amount, delta)
    }

    /// Creates a [`GetBlockchainInfoBalance`] for the Network Sustainability Mechanism (NSM)
    /// value balance (NU7) after the block at `height` on `network`. `amount` and `delta` are
    /// [ZIP 237]'s values. It is `monitored` from NU7 - 1, also when the balance is zero.
    ///
    /// The NSM value balance is not part of the issued supply, so it is not a value pool and
    /// is not counted in [`Self::chain_supply`].
    ///
    /// [ZIP 237]: https://zips.z.cash/zip-0237
    pub fn nsm(
        network: &zebra_chain::parameters::Network,
        height: zebra_chain::block::Height,
        amount: Amount<NonNegative>,
        delta: Option<Amount<NegativeAllowed>>,
    ) -> Self {
        Self {
            // The next block is at or after NU7 activation; `Height::MAX` has no next block.
            monitored: zebra_chain::parameters::NetworkUpgrade::Nu7
                .activation_height(network)
                .is_some_and(|activation_height| {
                    height
                        .next()
                        .map_or(true, |next_height| next_height >= activation_height)
                }),
            ..Self::new_internal("nsm", amount, delta)
        }
    }

    /// Converts a [`ValueBalance`] to a list of [`GetBlockchainInfoBalance`]s.
    pub fn value_pools(
        value_balance: ValueBalance<NonNegative>,
        delta_balance: Option<ValueBalance<NegativeAllowed>>,
    ) -> BlockchainValuePoolBalances {
        BlockchainValuePoolBalances::from([
            Self::transparent(
                value_balance.transparent_amount(),
                delta_balance.map(|b| b.transparent_amount()),
            ),
            Self::sprout(
                value_balance.sprout_amount(),
                delta_balance.map(|b| b.sprout_amount()),
            ),
            Self::sapling(
                value_balance.sapling_amount(),
                delta_balance.map(|b| b.sapling_amount()),
            ),
            Self::orchard(
                value_balance.orchard_amount(),
                delta_balance.map(|b| b.orchard_amount()),
            ),
            Self::deferred(
                value_balance.deferred_amount(),
                delta_balance.map(|b| b.deferred_amount()),
            ),
            // The Ironwood chain value pool balance is zero before NU6.3 activates.
            Self::ironwood(
                value_balance.ironwood_amount(),
                delta_balance.map(|b| b.ironwood_amount()),
            ),
            Self::fdldf(
                value_balance.fdldf_amount(),
                delta_balance.map(|b| b.fdldf_amount()),
            ),
        ])
    }

    // The NU7 NSM value balance is deliberately not a pool here: it is not part of the Issued
    // Supply, so `chain_supply()` correctly falls as fees are burned. `nsm()` reports it.

    /// Converts a [`ValueBalance`] to a [`GetBlockchainInfoBalance`] representing the total chain supply.
    pub fn chain_supply(value_balance: ValueBalance<NonNegative>) -> Self {
        Self::value_pools(value_balance, None)
            .into_iter()
            .reduce(|a, b| {
                GetBlockchainInfoBalance::new_internal(
                    "",
                    (a.chain_value_zat + b.chain_value_zat)
                        .expect("sum of value balances should not overflow"),
                    None,
                )
            })
            .expect("at least one pool")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool_entry(id: &str, zat: i64, delta_zat: Option<i64>) -> GetBlockchainInfoBalance {
        let amount = Amount::<NonNegative>::try_from(zat).expect("non-negative zatoshi amount");
        let delta = delta_zat
            .map(|d| Amount::<NegativeAllowed>::try_from(d).expect("valid signed zatoshi delta"));
        GetBlockchainInfoBalance::new_internal(id, amount, delta)
    }

    #[test]
    fn value_pools_uses_inline_storage_without_heap_spill() {
        let pools = GetBlockchainInfoBalance::zero_pools();
        assert!(matches!(pools.0, ValuePoolStorage::Inline { len: 7, .. }));
        assert_eq!(pools.len(), 7);
        assert_eq!(
            pools.pool("fdldf").map(|p| p.chain_value_zat()),
            Some(Amount::<NonNegative>::zero())
        );
        assert_eq!(pools.pool("unreported"), None);
    }

    #[test]
    fn inline_and_heap_storage_preserve_order_lookup_and_iteration() {
        for count in [
            0_usize,
            5,
            6,
            7,
            INLINE_VALUE_POOLS,
            INLINE_VALUE_POOLS + 1,
            12,
        ] {
            let expected: Vec<GetBlockchainInfoBalance> = (0..count)
                .map(|idx| {
                    let delta = match idx % 3 {
                        0 => None,
                        1 => Some(0),
                        _ => Some(i64::try_from(idx).expect("fits i64") * 10 - 25),
                    };
                    pool_entry(
                        &format!("pool_{idx}"),
                        i64::try_from(idx).expect("fits i64") * 100,
                        delta,
                    )
                })
                .collect();

            let json = serde_json::to_string(&expected).expect("serialize vec");
            let decoded: BlockchainValuePoolBalances =
                serde_json::from_str(&json).expect("deserialize variable-length pools");

            if count <= INLINE_VALUE_POOLS {
                assert!(
                    matches!(decoded.0, ValuePoolStorage::Inline { len, .. } if len == count),
                    "expected inline storage for {count} pools"
                );
            } else {
                assert!(
                    matches!(&decoded.0, ValuePoolStorage::Heap(v) if v.len() == count),
                    "expected heap storage for {count} pools"
                );
            }

            assert_eq!(decoded, expected);
            assert_eq!(decoded, expected.as_slice());
            assert_eq!(serde_json::to_string(&decoded).expect("re-encode"), json);

            for (idx, expected_entry) in expected.iter().enumerate() {
                assert_eq!(decoded.pool(&format!("pool_{idx}")), Some(expected_entry));
            }
            assert_eq!(decoded.pool("missing_pool"), None);

            // Owning iterator preserves ExactSizeIterator and DoubleEndedIterator semantics.
            let mut iter = decoded.clone().into_iter();
            assert_eq!(iter.len(), count);
            if count >= 2 {
                assert_eq!(iter.next().as_ref(), expected.first());
                assert_eq!(iter.next_back().as_ref(), expected.last());
                assert_eq!(iter.len(), count - 2);
            }
            let reversed: Vec<_> = decoded.clone().into_iter().rev().collect();
            let expected_reversed: Vec<_> = expected.iter().cloned().rev().collect();
            assert_eq!(reversed, expected_reversed);
            assert_eq!(decoded.into_vec(), expected);
        }
    }
}
