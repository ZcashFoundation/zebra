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

/// The Mainnet freeze heights of each pool that a later freeze announcement replaced.
///
/// A node refuses to start with one of these heights configured.
const MAINNET_SUPERSEDED_FREEZE_HEIGHTS: [(ShieldedPool, &[Height]); 3] = [
    (ShieldedPool::Sapling, &[]),
    (ShieldedPool::Orchard, &[]),
    (ShieldedPool::Ironwood, &[]),
];

/// The freeze heights of each pool on the default public Testnet that a later freeze announcement
/// replaced.
///
/// A node refuses to start with one of these heights configured.
const TESTNET_SUPERSEDED_FREEZE_HEIGHTS: [(ShieldedPool, &[Height]); 3] = [
    (ShieldedPool::Sapling, &[]),
    (ShieldedPool::Orchard, &[]),
    (ShieldedPool::Ironwood, &[]),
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

/// Returns the freeze heights of `pool` on `network` that a later freeze announcement replaced.
pub(crate) fn superseded_freeze_heights(
    network: &Network,
    pool: ShieldedPool,
) -> &'static [Height] {
    let heights = match network {
        Network::Mainnet => &MAINNET_SUPERSEDED_FREEZE_HEIGHTS,
        Network::Testnet(_) if network.is_default_testnet() => &TESTNET_SUPERSEDED_FREEZE_HEIGHTS,
        Network::Testnet(_) => return &[],
    };

    heights
        .iter()
        .find(|(superseded_pool, _)| *superseded_pool == pool)
        .map_or(&[], |(_, heights)| heights)
}

/// The freeze height of each shielded pool that the operator configured, from the config
/// table `consensus.shielded_pool_freeze_heights`.
///
/// Operators set a height only when a freeze announcement asks them to, until a release builds it
/// in.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ShieldedPoolFreezeHeights {
    /// The height from which the Sapling pool is frozen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sapling: Option<Height>,

    /// The height from which the Orchard pool is frozen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orchard: Option<Height>,

    /// The height from which the Ironwood pool is frozen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ironwood: Option<Height>,
}

impl ShieldedPoolFreezeHeights {
    /// Returns the configured freeze height of `pool`.
    pub fn get(&self, pool: ShieldedPool) -> Option<Height> {
        match pool {
            ShieldedPool::Sapling => self.sapling,
            ShieldedPool::Orchard => self.orchard,
            ShieldedPool::Ironwood => self.ironwood,
        }
    }

    /// Returns `true` if no pool has a configured freeze height.
    pub fn is_empty(&self) -> bool {
        ShieldedPool::ALL
            .into_iter()
            .all(|pool| self.get(pool).is_none())
    }
}

/// A configured freeze height that a node refuses to start with.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum ShieldedPoolFreezeError {
    /// The configured height differs from the height built into this release.
    #[error(
        "consensus.shielded_pool_freeze_heights.{pool} is {}, but this release freezes the {pool} \
         pool from height {}. Remove the configured height",
        configured.0,
        builtin.0
    )]
    ConflictsWithBuiltin {
        /// The pool.
        pool: ShieldedPool,
        /// The configured height.
        configured: Height,
        /// The height built into this release.
        builtin: Height,
    },

    /// A later freeze announcement replaced the configured height.
    #[error(
        "consensus.shielded_pool_freeze_heights.{pool} is {}, a freeze height that a later \
         freeze announcement replaced. Configure the height from the latest announcement",
        configured.0
    )]
    Superseded {
        /// The pool.
        pool: ShieldedPool,
        /// The configured height.
        configured: Height,
    },

    /// The configured height is at or below the last checkpoint of this release, and this
    /// release doesn't build it in.
    #[error(
        "consensus.shielded_pool_freeze_heights.{pool} is {}, which is at or below the last \
         checkpoint of this release, at height {}. Zebra doesn't check a freeze in checkpointed \
         blocks, so it can only apply this height if it is built in. Upgrade to a release that \
         has it built in",
        configured.0,
        max_checkpoint_height.0
    )]
    AtOrBelowCheckpoint {
        /// The pool.
        pool: ShieldedPool,
        /// The configured height.
        configured: Height,
        /// The height of the last checkpoint of this release.
        max_checkpoint_height: Height,
    },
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

impl std::fmt::Display for FreezeHeightSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Builtin => "built-in",
            Self::Configured => "configured",
        })
    }
}

/// The effective freeze height of a shielded pool, and where it comes from.
#[derive(Copy, Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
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
        Self::builtin_from(|pool| builtin_freeze_height(network, pool))
    }

    /// Returns the effective freeze heights on `network`, with the `configured` heights.
    ///
    /// A pool's built-in height takes precedence over its configured height.
    /// `max_checkpoint_height` is the height of the last checkpoint in this release's checkpoint
    /// list, whether or not the node syncs with checkpoints.
    ///
    /// # Errors
    ///
    /// Returns an error for the first pool whose configured height differs from its built-in
    /// height, or, if it has no built-in height, was replaced by a later freeze announcement or
    /// is at or below `max_checkpoint_height`.
    pub fn new(
        network: &Network,
        configured: &ShieldedPoolFreezeHeights,
        max_checkpoint_height: Height,
    ) -> Result<Self, ShieldedPoolFreezeError> {
        Self::with_tables(
            |pool| builtin_freeze_height(network, pool),
            |pool| superseded_freeze_heights(network, pool),
            configured,
            max_checkpoint_height,
        )
    }

    /// Returns the effective freeze heights from the `builtin` and `superseded` heights of each
    /// pool, like [`Self::new`] does from this release's tables.
    pub(crate) fn with_tables<'a>(
        builtin: impl Fn(ShieldedPool) -> Option<Height>,
        superseded: impl Fn(ShieldedPool) -> &'a [Height],
        configured: &ShieldedPoolFreezeHeights,
        max_checkpoint_height: Height,
    ) -> Result<Self, ShieldedPoolFreezeError> {
        let mut freezes = Self::builtin_from(&builtin);

        for pool in ShieldedPool::ALL {
            let Some(configured) = configured.get(pool) else {
                continue;
            };

            if let Some(builtin) = builtin(pool) {
                if configured != builtin {
                    return Err(ShieldedPoolFreezeError::ConflictsWithBuiltin {
                        pool,
                        configured,
                        builtin,
                    });
                }
                continue;
            }

            if superseded(pool).contains(&configured) {
                return Err(ShieldedPoolFreezeError::Superseded { pool, configured });
            }
            if configured <= max_checkpoint_height {
                return Err(ShieldedPoolFreezeError::AtOrBelowCheckpoint {
                    pool,
                    configured,
                    max_checkpoint_height,
                });
            }

            *freezes.freeze_mut(pool) = Some(ShieldedPoolFreeze {
                height: configured,
                source: FreezeHeightSource::Configured,
            });
        }

        Ok(freezes)
    }

    /// Returns the freezes with the `builtin` height of each pool.
    fn builtin_from(builtin: impl Fn(ShieldedPool) -> Option<Height>) -> Self {
        let mut freezes = Self::default();

        for pool in ShieldedPool::ALL {
            *freezes.freeze_mut(pool) = builtin(pool).map(|height| ShieldedPoolFreeze {
                height,
                source: FreezeHeightSource::Builtin,
            });
        }

        freezes
    }

    /// Returns `true` if no pool has a freeze height.
    pub fn is_empty(&self) -> bool {
        self.heights().next().is_none()
    }

    /// Returns each pool that has a freeze height, with its freeze.
    pub fn iter(&self) -> impl Iterator<Item = (ShieldedPool, ShieldedPoolFreeze)> {
        let freezes = *self;

        ShieldedPool::ALL
            .into_iter()
            .filter_map(move |pool| freezes.get(pool).map(|freeze| (pool, freeze)))
    }

    /// Returns the pools that are frozen at `height`.
    pub fn frozen_pools(&self, height: Height) -> Vec<ShieldedPool> {
        self.iter()
            .filter(|(_, freeze)| height >= freeze.height)
            .map(|(pool, _)| pool)
            .collect()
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
        self.iter().map(|(_, freeze)| freeze.height)
    }
}
