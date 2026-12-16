//! Configuration for semantic verification which is run in parallel.

use serde::{Deserialize, Serialize};
use zebra_chain::parameters::{
    Network, NoteCreationClosureHeights, ShieldedPoolFreezeError, ShieldedPoolFreezeHeights,
    ShieldedPoolFreezes,
};

/// Configuration for parallel semantic verification:
/// <https://zebra.zfnd.org/dev/rfcs/0002-parallel-verification.html#definitions>
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(
    deny_unknown_fields,
    default,
    from = "InnerConfig",
    into = "InnerConfig"
)]
pub struct Config {
    /// Should Zebra make sure that it follows the consensus chain while syncing?
    /// This is a developer-only option.
    ///
    /// # Security
    ///
    /// Disabling this option leaves your node vulnerable to some kinds of chain-based attacks.
    /// Zebra regularly updates its checkpoints to ensure nodes are following the best chain.
    ///
    /// # Details
    ///
    /// This option is `true` by default, because it prevents some kinds of chain attacks.
    ///
    /// Disabling this option makes Zebra start full validation earlier.
    /// It is slower and less secure.
    ///
    /// Zebra requires some checkpoints to simplify validation of legacy network upgrades.
    /// Required checkpoints are always active, even when this option is `false`.
    ///
    /// # Deprecation
    ///
    /// For security reasons, this option might be deprecated or ignored in a future Zebra
    /// release.
    pub checkpoint_sync: bool,

    /// The heights from which shielded pools are frozen, under the draft ZIP "Emergency Freeze
    /// of Shielded Pools" (<https://github.com/zcash/zips/pull/1540>).
    ///
    /// From a pool's freeze height, Zebra rejects every transaction with a component in the pool,
    /// including coinbase transactions. Set a height only when a freeze announcement asks you to.
    /// A later Zebra release builds the height in.
    ///
    /// Zebra refuses to start if a height differs from the one built into this release, was
    /// replaced by a later announcement, or, when the pool has no built-in height, is at or below
    /// the last checkpoint of this release. It also refuses to start if a stored block at or above
    /// a freeze height has a component in the frozen pool.
    pub shielded_pool_freeze_heights: ShieldedPoolFreezeHeights,

    /// The height from which each of the Sapling and Orchard pools is closed to note creation,
    /// under the draft ZIP "Closing the Sapling and Orchard Pools to Note Creation"
    /// (<https://github.com/zcash/zips/pull/1582>).
    ///
    /// From the Sapling height, Zebra rejects every transaction with a Sapling output. From the
    /// Orchard height, it rejects every transaction with Orchard pool actions that have outputs
    /// enabled. A closed pool can still be spent from, unlike a pool that
    /// `shielded_pool_freeze_heights` freezes. The draft ZIP closes both pools at one height, so
    /// set the same height for both to adopt it. Set a height only when a soft fork announcement
    /// asks you to. A later Zebra release builds the heights in.
    ///
    /// Zebra refuses to start if a height differs from the one built into this release, or, when
    /// none is built in, is below the NU8 activation height, or is at or below the last
    /// checkpoint of this release. It also refuses to start if a stored block at or above a
    /// height breaks the closure.
    pub note_creation_closure_heights: NoteCreationClosureHeights,
}

impl Config {
    /// Returns the effective shielded pool freeze heights on `network`, from the heights built
    /// into this release and the configured heights, with the effective note creation closure
    /// heights.
    ///
    /// # Errors
    ///
    /// Returns an error if a configured height is one that a node must refuse to start with.
    pub fn shielded_pool_freezes(
        &self,
        network: &Network,
    ) -> Result<ShieldedPoolFreezes, ShieldedPoolFreezeError> {
        // Zebra checks the stored blocks up to the last checkpoint against the checkpoint list
        // whether or not it syncs with checkpoints, so this is the whole list's last checkpoint.
        let max_checkpoint_height = network.checkpoint_list().max_height();

        ShieldedPoolFreezes::new(
            network,
            &self.shielded_pool_freeze_heights,
            max_checkpoint_height,
        )?
        .with_note_creation_closure_heights(
            network,
            &self.note_creation_closure_heights,
            max_checkpoint_height,
        )
    }
}

impl From<InnerConfig> for Config {
    fn from(
        InnerConfig {
            checkpoint_sync,
            shielded_pool_freeze_heights,
            note_creation_closure_heights,
            ..
        }: InnerConfig,
    ) -> Self {
        Self {
            checkpoint_sync,
            shielded_pool_freeze_heights,
            note_creation_closure_heights,
        }
    }
}

impl From<Config> for InnerConfig {
    fn from(
        Config {
            checkpoint_sync,
            shielded_pool_freeze_heights,
            note_creation_closure_heights,
        }: Config,
    ) -> Self {
        Self {
            checkpoint_sync,
            shielded_pool_freeze_heights,
            note_creation_closure_heights,
            _debug_skip_parameter_preload: false,
        }
    }
}

/// Inner consensus configuration for backwards compatibility with older `zebrad.toml` files,
/// which contain fields that have been removed.
///
/// Rust API callers should use [`Config`].
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct InnerConfig {
    /// See [`Config`] for more details.
    pub checkpoint_sync: bool,

    /// See [`Config`] for more details.
    ///
    /// Left out of generated configs while no height is set.
    #[serde(skip_serializing_if = "ShieldedPoolFreezeHeights::is_empty")]
    pub shielded_pool_freeze_heights: ShieldedPoolFreezeHeights,

    /// See [`Config`] for more details.
    ///
    /// Left out of generated configs while no pool has a note creation closure height.
    #[serde(skip_serializing_if = "NoteCreationClosureHeights::is_empty")]
    pub note_creation_closure_heights: NoteCreationClosureHeights,

    #[serde(skip_serializing, rename = "debug_skip_parameter_preload")]
    /// Unused config field for backwards compatibility.
    pub _debug_skip_parameter_preload: bool,
}

// we like our default configs to be explicit
#[allow(unknown_lints)]
#[allow(clippy::derivable_impls)]
impl Default for Config {
    fn default() -> Self {
        Self {
            checkpoint_sync: true,
            shielded_pool_freeze_heights: ShieldedPoolFreezeHeights::default(),
            note_creation_closure_heights: NoteCreationClosureHeights::default(),
        }
    }
}

impl Default for InnerConfig {
    fn default() -> Self {
        Self {
            checkpoint_sync: Config::default().checkpoint_sync,
            shielded_pool_freeze_heights: Config::default().shielded_pool_freeze_heights,
            note_creation_closure_heights: Config::default().note_creation_closure_heights,
            _debug_skip_parameter_preload: false,
        }
    }
}
