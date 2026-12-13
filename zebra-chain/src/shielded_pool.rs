//! The shielded chain value pools that node policy can refuse and that consensus can freeze.

use std::fmt;

use zcash_primitives::transaction::zip248::BundleType;

#[cfg(any(test, feature = "proptest-impl"))]
use proptest_derive::Arbitrary;

/// A shielded pool that a node can refuse transactions and coinbase outputs in, and that a
/// shielded pool freeze can apply to.
#[derive(
    Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, serde::Serialize, serde::Deserialize,
)]
#[cfg_attr(any(test, feature = "proptest-impl"), derive(Arbitrary))]
#[serde(rename_all = "lowercase")]
pub enum ShieldedPool {
    /// The Sapling pool.
    Sapling,
    /// The Orchard pool, which an Orchard receiver is paid into before NU6.3.
    Orchard,
    /// The Ironwood pool, which an Orchard receiver is paid into from NU6.3.
    Ironwood,
}

/// Prints the name that the config and the command line use for the pool.
impl fmt::Display for ShieldedPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        serde::Serialize::serialize(self, f)
    }
}

impl ShieldedPool {
    /// Every shielded pool.
    pub const ALL: [Self; 3] = [Self::Sapling, Self::Orchard, Self::Ironwood];

    /// Returns the ZIP 248 bundle type of this pool's bundles and value pool deltas in version 7
    /// transactions.
    pub fn bundle_type(self) -> BundleType {
        match self {
            Self::Sapling => BundleType::SAPLING,
            Self::Orchard => BundleType::ORCHARD,
            Self::Ironwood => BundleType::IRONWOOD,
        }
    }
}
