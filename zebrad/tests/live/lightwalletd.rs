use color_eyre::eyre::Result;

use crate::common::{
    lightwalletd::lwd_integration_test, test_type::TestType::LaunchWithEmptyState,
};

/// Make sure `lightwalletd` works with Zebra, when both their states are empty.
///
/// Requires `lightwalletd` on PATH and access to live Mainnet peers.
#[test]
#[ignore = "needs public peers and lightwalletd"]
fn lwd_integration() -> Result<()> {
    lwd_integration_test(LaunchWithEmptyState {
        launches_lightwalletd: true,
    })
}
