//! The heights from which shielded pools are frozen.
//!
//! The draft ZIP "Emergency Freeze of Shielded Pools" (<https://github.com/zcash/zips/pull/1540>)
//! defines a soft fork, held in reserve, that freezes a shielded pool from its freeze height: no
//! transaction at or above that height may have a component in the pool. The freeze persists
//! across network upgrades.
//!
//! Every built-in freeze height is undefined, so the freeze changes nothing until one is set.

use crate::{block::Height, shielded_pool::ShieldedPool, transaction::Transaction};

use super::Network;

/// The built-in Mainnet freeze height of each pool.
///
/// A release must not include a built-in freeze height until the freeze it assigns has been
/// enforced.
const MAINNET_BUILTIN_FREEZE_HEIGHTS: [(ShieldedPool, Option<Height>); 3] = [
    (ShieldedPool::Sapling, None),
    (ShieldedPool::Orchard, None),
    (ShieldedPool::Ironwood, None),
];

/// The built-in freeze height of each pool on the default public Testnet.
///
/// A release must not include a built-in freeze height until the freeze it assigns has been
/// enforced.
const TESTNET_BUILTIN_FREEZE_HEIGHTS: [(ShieldedPool, Option<Height>); 3] = [
    (ShieldedPool::Sapling, None),
    (ShieldedPool::Orchard, None),
    (ShieldedPool::Ironwood, None),
];

/// Returns the freeze height of `pool` that this release has built in for `network`.
///
/// Only Mainnet and the default public Testnet have built-in freeze heights.
fn builtin_freeze_height(network: &Network, pool: ShieldedPool) -> Option<Height> {
    let heights = match network {
        Network::Mainnet => &MAINNET_BUILTIN_FREEZE_HEIGHTS,
        Network::Testnet(_) if network.is_default_testnet() => &TESTNET_BUILTIN_FREEZE_HEIGHTS,
        Network::Testnet(_) => return None,
    };

    heights
        .iter()
        .find(|(builtin_pool, _)| *builtin_pool == pool)
        .and_then(|(_, height)| *height)
}

/// Where an effective freeze height comes from.
#[derive(Copy, Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FreezeHeightSource {
    /// The height is built into this release.
    Builtin,
    /// The operator configured the height.
    Configured,
}

/// The effective freeze height of a shielded pool, and where it comes from.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ShieldedPoolFreeze {
    /// The first height at which the pool is frozen.
    pub height: Height,
    /// Where the height comes from.
    pub source: FreezeHeightSource,
}

/// The effective freeze height of each shielded pool on one network.
///
/// From a pool's freeze height, every transaction, including a coinbase transaction, must have no
/// component in the pool. See [`Transaction::uses_shielded_pool`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ShieldedPoolFreezes {
    sapling: Option<ShieldedPoolFreeze>,
    orchard: Option<ShieldedPoolFreeze>,
    ironwood: Option<ShieldedPoolFreeze>,
}

impl ShieldedPoolFreezes {
    /// Returns the freeze heights that this release has built in for `network`.
    pub fn builtin(network: &Network) -> Self {
        let mut freezes = Self::default();

        for pool in ShieldedPool::ALL {
            *freezes.freeze_mut(pool) =
                builtin_freeze_height(network, pool).map(|height| ShieldedPoolFreeze {
                    height,
                    source: FreezeHeightSource::Builtin,
                });
        }

        freezes
    }

    /// Returns these freezes with `pool` frozen from `height`, as if the operator configured it.
    ///
    /// This doesn't check the height against the built-in freeze heights, so it is only for tests.
    #[cfg(any(test, feature = "proptest-impl"))]
    pub fn with_configured_height(mut self, pool: ShieldedPool, height: Height) -> Self {
        *self.freeze_mut(pool) = Some(ShieldedPoolFreeze {
            height,
            source: FreezeHeightSource::Configured,
        });
        self
    }

    /// Returns the effective freeze of `pool`, or `None` if it has no freeze height.
    pub fn get(&self, pool: ShieldedPool) -> Option<ShieldedPoolFreeze> {
        match pool {
            ShieldedPool::Sapling => self.sapling,
            ShieldedPool::Orchard => self.orchard,
            ShieldedPool::Ironwood => self.ironwood,
        }
    }

    fn freeze_mut(&mut self, pool: ShieldedPool) -> &mut Option<ShieldedPoolFreeze> {
        match pool {
            ShieldedPool::Sapling => &mut self.sapling,
            ShieldedPool::Orchard => &mut self.orchard,
            ShieldedPool::Ironwood => &mut self.ironwood,
        }
    }

    /// Returns `true` if `pool` is frozen at `height`.
    pub fn is_frozen(&self, pool: ShieldedPool, height: Height) -> bool {
        self.get(pool).is_some_and(|freeze| height >= freeze.height)
    }

    /// Returns the first pool that is frozen at `height` and that `transaction` has a component
    /// in, with its freeze, or `None` if the transaction is valid under the freezes at `height`.
    pub fn frozen_pool_used_by(
        &self,
        transaction: &Transaction,
        height: Height,
    ) -> Option<(ShieldedPool, ShieldedPoolFreeze)> {
        ShieldedPool::ALL.into_iter().find_map(|pool| {
            let freeze = self.get(pool).filter(|freeze| height >= freeze.height)?;
            transaction
                .uses_shielded_pool(pool)
                .then_some((pool, freeze))
        })
    }

    /// Returns `true` if `height` is the freeze height of any pool.
    pub fn is_freeze_height(&self, height: Height) -> bool {
        self.heights().any(|freeze_height| freeze_height == height)
    }

    /// Returns the freeze height of each pool that has one. Pools can share a height.
    pub fn heights(&self) -> impl Iterator<Item = Height> {
        let freezes = *self;

        ShieldedPool::ALL
            .into_iter()
            .filter_map(move |pool| freezes.get(pool))
            .map(|freeze| freeze.height)
    }
}
