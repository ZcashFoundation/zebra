//! Networks for tests that run the same checks on several networks.
//!
//! Pick the smallest set the property under test holds for:
//! - [`public`] for checks that depend on the public networks' blocks, checkpoints,
//!   proof of work, difficulty, or activation heights.
//! - [`all_kinds`] for checks that hold on every kind of network, such as pure subsidy
//!   or encoding rules.
//! - [`with_activations`] for a Regtest network with specific upgrade activation heights.

use super::{
    testnet::{ConfiguredActivationHeights, RegtestParameters},
    Network,
};

/// Returns Mainnet and the default public Testnet.
pub fn public() -> [Network; 2] {
    [Network::Mainnet, Network::new_default_testnet()]
}

/// Returns Mainnet, the default public Testnet, and the default Regtest.
///
/// Regtest disables proof of work and has its own difficulty, halving, and peer rules,
/// so use this only for checks that don't depend on any of them.
pub fn all_kinds() -> [Network; 3] {
    [
        Network::Mainnet,
        Network::new_default_testnet(),
        Network::new_regtest(RegtestParameters::default()),
    ]
}

/// Returns a Regtest network with the provided upgrade activation heights.
///
/// Unset upgrades through Canopy inherit the preceding effective upgrade's height (starting at
/// height 1 if Overwinter is unset). An unset upgrade after Canopy activates with the next
/// configured upgrade, so configuring only NU6 at height 10 also activates NU5 at height 10.
pub fn with_activations(activation_heights: ConfiguredActivationHeights) -> Network {
    Network::new_regtest(activation_heights.into())
}
