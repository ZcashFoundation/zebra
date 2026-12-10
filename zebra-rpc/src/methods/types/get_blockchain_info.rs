//! Types used in `getblockchaininfo` RPC method.

use derive_getters::Getters;
use derive_new::new;
use zebra_chain::{
    amount::{Amount, NegativeAllowed, NonNegative},
    value_balance::ValueBalance,
};

use crate::methods::BlockchainValuePoolBalances;
use zec::Zec;

use super::*;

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
        [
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
        ]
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
