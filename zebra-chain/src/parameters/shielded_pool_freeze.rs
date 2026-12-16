//! The heights from which shielded pools are frozen.
//!
//! The draft ZIP "Emergency Freeze of Shielded Pools" (<https://github.com/zcash/zips/pull/1540>)
//! defines a soft fork, held in reserve, that freezes a shielded pool from its freeze height: no
//! transaction at or above that height may have a component in the pool. The freeze persists
//! across network upgrades.
//!
//! Every built-in freeze height is undefined, so the freeze changes nothing until one is set.
//!
//! The draft ZIP "Closing the Sapling and Orchard Pools to Note Creation"
//! (<https://github.com/zcash/zips/pull/1582>) defines a narrower soft fork: from the note
//! creation closure height, no transaction may have a Sapling output, or Orchard pool actions
//! with outputs enabled, and an Orchard anchor must be the final treestate of a block below that
//! height. Spends from both pools stay valid. The rule on anchors needs the chain, so the state
//! applies it.
//!
//! Each of the two pools has its own closure height here, next to its freeze height, so a pool can
//! be closed to note creation, frozen, or closed and later frozen. The draft ZIP closes both
//! pools at one height, which is the same closure height for each pool. No closure height is
//! built in, so there is none until one is configured.

use crate::{block::Height, shielded_pool::ShieldedPool, transaction::Transaction};

use super::{Network, NetworkUpgrade};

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

/// The built-in Mainnet note creation closure height of each pool.
///
/// A release must not include a built-in closure height until the closure it assigns has been
/// enforced.
const MAINNET_BUILTIN_NOTE_CREATION_CLOSURE_HEIGHTS: NoteCreationClosureHeights =
    NoteCreationClosureHeights {
        sapling: None,
        orchard: None,
    };

/// The built-in note creation closure height of each pool on the default public Testnet.
///
/// A release must not include a built-in closure height until the closure it assigns has been
/// enforced.
const TESTNET_BUILTIN_NOTE_CREATION_CLOSURE_HEIGHTS: NoteCreationClosureHeights =
    NoteCreationClosureHeights {
        sapling: None,
        orchard: None,
    };

/// Returns the note creation closure heights that this release has built in for `network`.
///
/// Only Mainnet and the default public Testnet have built-in closure heights.
fn builtin_note_creation_closure_heights(network: &Network) -> NoteCreationClosureHeights {
    match network {
        Network::Mainnet => MAINNET_BUILTIN_NOTE_CREATION_CLOSURE_HEIGHTS,
        Network::Testnet(_) if network.is_default_testnet() => {
            TESTNET_BUILTIN_NOTE_CREATION_CLOSURE_HEIGHTS
        }
        Network::Testnet(_) => NoteCreationClosureHeights::default(),
    }
}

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

/// The height from which each shielded pool is closed to note creation, from the config table
/// `consensus.note_creation_closure_heights`.
///
/// The draft ZIP closes the Sapling and Orchard pools, so only they can have a height. Operators
/// set a height only when a soft fork announcement asks them to, until a release builds it in.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct NoteCreationClosureHeights {
    /// The height from which the Sapling pool is closed to note creation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sapling: Option<Height>,

    /// The height from which the Orchard pool is closed to note creation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orchard: Option<Height>,
}

impl NoteCreationClosureHeights {
    /// Returns the note creation closure height of `pool`. The Ironwood pool never has one.
    pub fn get(&self, pool: ShieldedPool) -> Option<Height> {
        match pool {
            ShieldedPool::Sapling => self.sapling,
            ShieldedPool::Orchard => self.orchard,
            ShieldedPool::Ironwood => None,
        }
    }

    /// Returns `true` if no pool has a note creation closure height.
    pub fn is_empty(&self) -> bool {
        self.iter().next().is_none()
    }

    /// Returns each pool that has a note creation closure height, with its height.
    pub fn iter(&self) -> impl Iterator<Item = (ShieldedPool, Height)> {
        let heights = *self;

        ShieldedPool::ALL
            .into_iter()
            .filter_map(move |pool| heights.get(pool).map(|height| (pool, height)))
    }
}

/// A configured freeze height or note creation closure height that a node refuses to start with.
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

    /// The configured note creation closure height of a pool differs from the height built into
    /// this release.
    #[error(
        "consensus.note_creation_closure_heights.{pool} is {}, but this release closes the {pool} \
         pool to note creation from height {}. Remove the configured height",
        configured.0,
        builtin.0
    )]
    NoteCreationClosureConflictsWithBuiltin {
        /// The pool.
        pool: ShieldedPool,
        /// The configured height.
        configured: Height,
        /// The height built into this release.
        builtin: Height,
    },

    /// The configured note creation closure height of a pool is below the NU8 activation height.
    #[error(
        "consensus.note_creation_closure_heights.{pool} is {}, but a pool can't be closed to note \
         creation before NU8, which {}",
        configured.0,
        nu8_activation_height.map_or_else(
            || "has no activation height on this network".to_string(),
            |height| format!("activates at height {}", height.0)
        )
    )]
    NoteCreationClosureBeforeNu8 {
        /// The pool.
        pool: ShieldedPool,
        /// The configured height.
        configured: Height,
        /// The NU8 activation height on the network, if it has one.
        nu8_activation_height: Option<Height>,
    },

    /// The configured note creation closure height of a pool is at or below the last checkpoint
    /// of this release, and this release doesn't build it in.
    #[error(
        "consensus.note_creation_closure_heights.{pool} is {}, which is at or below the last \
         checkpoint of this release, at height {}. Zebra doesn't check a closure in checkpointed \
         blocks, so it can only apply this height if it is built in. Upgrade to a release that \
         has it built in",
        configured.0,
        max_checkpoint_height.0
    )]
    NoteCreationClosureAtOrBelowCheckpoint {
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

/// The effective freeze height of each shielded pool on one network, and the effective height
/// from which the Sapling pool and the Orchard pool are each closed to note creation.
///
/// From a pool's freeze height, every transaction, including a coinbase transaction, must have no
/// component in the pool. See [`Transaction::uses_shielded_pool`].
///
/// From a pool's note creation closure height, every transaction must create no notes in the
/// pool, and can still spend from it. See [`Self::note_creation_closure_broken_by`]. A pool can
/// have both heights: the closure only matters below the freeze height, because a frozen pool
/// has no components at all.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ShieldedPoolFreezes {
    sapling: Option<ShieldedPoolFreeze>,
    orchard: Option<ShieldedPoolFreeze>,
    ironwood: Option<ShieldedPoolFreeze>,
    note_creation_closure_heights: NoteCreationClosureHeights,
}

impl ShieldedPoolFreezes {
    /// Returns the freeze heights and the note creation closure heights that this release has
    /// built in for `network`.
    pub fn builtin(network: &Network) -> Self {
        Self {
            note_creation_closure_heights: builtin_note_creation_closure_heights(network),
            ..Self::builtin_from(|pool| builtin_freeze_height(network, pool))
        }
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

    /// Returns these freezes, with each pool closed to note creation from its effective closure
    /// height on `network`: the height built into this release, or else its `configured` height,
    /// or still open if it has neither.
    ///
    /// `max_checkpoint_height` is the height of the last checkpoint in this release's checkpoint
    /// list, as in [`Self::new`].
    ///
    /// # Errors
    ///
    /// Returns an error for the first pool whose configured height differs from its built-in
    /// height, or, if it has no built-in height, is below the NU8 activation height of `network`,
    /// which the draft ZIP requires it to be at or above, or is at or below
    /// `max_checkpoint_height`.
    pub fn with_note_creation_closure_heights(
        self,
        network: &Network,
        configured: &NoteCreationClosureHeights,
        max_checkpoint_height: Height,
    ) -> Result<Self, ShieldedPoolFreezeError> {
        self.with_note_creation_closure_tables(
            builtin_note_creation_closure_heights(network),
            NetworkUpgrade::Nu8.activation_height(network),
            configured,
            max_checkpoint_height,
        )
    }

    /// Returns these freezes with the effective note creation closure heights, from the `builtin`
    /// heights and the NU8 activation height, like [`Self::with_note_creation_closure_heights`]
    /// does from this release's heights and the network's.
    pub(crate) fn with_note_creation_closure_tables(
        mut self,
        builtin: NoteCreationClosureHeights,
        nu8_activation_height: Option<Height>,
        configured: &NoteCreationClosureHeights,
        max_checkpoint_height: Height,
    ) -> Result<Self, ShieldedPoolFreezeError> {
        for (pool, configured) in configured.iter() {
            if let Some(builtin) = builtin.get(pool) {
                if configured != builtin {
                    return Err(
                        ShieldedPoolFreezeError::NoteCreationClosureConflictsWithBuiltin {
                            pool,
                            configured,
                            builtin,
                        },
                    );
                }
                continue;
            }

            if nu8_activation_height.is_none_or(|nu8| configured < nu8) {
                return Err(ShieldedPoolFreezeError::NoteCreationClosureBeforeNu8 {
                    pool,
                    configured,
                    nu8_activation_height,
                });
            }
            if configured <= max_checkpoint_height {
                return Err(
                    ShieldedPoolFreezeError::NoteCreationClosureAtOrBelowCheckpoint {
                        pool,
                        configured,
                        max_checkpoint_height,
                    },
                );
            }
        }

        self.note_creation_closure_heights = NoteCreationClosureHeights {
            sapling: builtin.sapling.or(configured.sapling),
            orchard: builtin.orchard.or(configured.orchard),
        };
        Ok(self)
    }

    /// Returns these freezes with `pool` closed to note creation from `height`, as if the
    /// operator configured it.
    ///
    /// This doesn't check the height, so it is only for tests.
    ///
    /// # Panics
    ///
    /// If `pool` is the Ironwood pool, which the draft ZIP doesn't close to note creation.
    #[cfg(any(test, feature = "proptest-impl"))]
    pub fn with_unchecked_note_creation_closure_height(
        mut self,
        pool: ShieldedPool,
        height: Height,
    ) -> Self {
        let closure_height = match pool {
            ShieldedPool::Sapling => &mut self.note_creation_closure_heights.sapling,
            ShieldedPool::Orchard => &mut self.note_creation_closure_heights.orchard,
            ShieldedPool::Ironwood => {
                panic!("the draft ZIP doesn't close the Ironwood pool to note creation")
            }
        };
        *closure_height = Some(height);
        self
    }

    /// Returns the first height at which each pool is closed to note creation. A pool without a
    /// height stays open.
    pub fn note_creation_closure_heights(&self) -> NoteCreationClosureHeights {
        self.note_creation_closure_heights
    }

    /// Returns `true` if `height` is the note creation closure height of any pool.
    pub fn is_note_creation_closure_height(&self, height: Height) -> bool {
        self.note_creation_closure_heights
            .iter()
            .any(|(_, closure_height)| closure_height == height)
    }

    /// Returns the first pool that is closed to note creation at `height` and that `transaction`
    /// can create a note in, with the pool's closure height, or `None` if the transaction is
    /// valid under the closures at `height`.
    ///
    /// # Consensus
    ///
    /// From the note creation closure height onward:
    ///
    /// > A transaction MUST NOT contain any Sapling Output descriptions.
    ///
    /// > If a transaction contains any Orchard-pool Action descriptions, the `enableOutputs` flag
    /// > that applies to them MUST be 0.
    ///
    /// <https://github.com/zcash/zips/pull/1582>
    ///
    /// The first rule applies from the closure height of the Sapling pool, and the second from
    /// the closure height of the Orchard pool. The rules apply to every transaction version, and
    /// to coinbase transactions. An Orchard bundle always has actions, so the second rule checks
    /// the flags of the bundle. Ironwood pool actions are in a separate bundle, which the rules
    /// leave alone.
    ///
    /// The draft ZIP has a third rule, on the anchor of Orchard pool actions. It depends on the
    /// chain, so this doesn't check it: the state does, where it checks that anchors are final
    /// treestates.
    pub fn note_creation_closure_broken_by(
        &self,
        transaction: &Transaction,
        height: Height,
    ) -> Option<(ShieldedPool, Height)> {
        let closed_from = |pool| {
            self.note_creation_closure_heights
                .get(pool)
                .filter(|closure_height| height >= *closure_height)
                .map(|closure_height| (pool, closure_height))
        };

        closed_from(ShieldedPool::Sapling)
            .filter(|_| transaction.sapling_outputs().next().is_some())
            .or_else(|| {
                closed_from(ShieldedPool::Orchard).filter(|_| {
                    transaction
                        .orchard_flags()
                        .is_some_and(|flags| flags.outputs_enabled())
                })
            })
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
