//! Tests that start from the `tip` disk.

use color_eyre::eyre::Result;
use zebra_chain::parameters::Network;

/// Test `zebra-checkpoints` against a synced chain.
///
/// See [`crate::common::checkpoints`] for more information.
#[tokio::test]
#[ignore = "needs a chain disk"]
async fn generate_checkpoints() -> Result<()> {
    crate::common::checkpoints::run(Network::new_default_testnet()).await
}
