//! Tests that start from the `checkpoint` disk.

use color_eyre::eyre::Result;
use zebra_chain::parameters::Network;

/// Sync past the mandatory checkpoint with full validation.
#[test]
#[ignore = "needs a chain disk"]
fn sync_past_mandatory_checkpoint() -> Result<()> {
    let _init_guard = zebra_test::init();
    crate::common::sync::sync_past_mandatory_checkpoint(Network::new_default_testnet())
}
