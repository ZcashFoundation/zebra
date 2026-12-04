use color_eyre::eyre::Result;

use crate::common::test_type::TestType::*;

use crate::common::lightwalletd::lwd_integration_test;

/// Make sure `lightwalletd` works with Zebra, when both their states are empty.
///
/// Requires `lightwalletd` on PATH and access to live Mainnet peers.
#[test]
#[ignore]
fn lwd_integration() -> Result<()> {
    lwd_integration_test(LaunchWithEmptyState {
        launches_lightwalletd: true,
    })
}

/// Make sure `lightwalletd` can sync from Zebra, in update sync mode.
///
/// Requires:
/// - `lightwalletd` on PATH and access to live Mainnet peers,
/// - a persistent cached state directory path is configured (e.g., via `ZEBRA_STATE__CACHE_DIR`), and
/// - Zebra is compiled with `--features=lightwalletd-grpc-tests`.
#[test]
#[ignore]
#[cfg(feature = "lightwalletd-grpc-tests")]
fn lwd_sync_update() -> Result<()> {
    lwd_integration_test(UpdateCachedState)
}

/// Test sending transactions using a lightwalletd instance connected to a zebrad instance.
///
/// See [`crate::common::lightwalletd::send_transaction_test`] for more information.
#[tokio::test]
#[ignore]
#[cfg(feature = "lightwalletd-grpc-tests")]
async fn lwd_rpc_send_tx() -> Result<()> {
    crate::common::lightwalletd::send_transaction_test::run().await
}

/// Test all the rpc methods a wallet connected to lightwalletd can call.
///
/// See [`crate::common::lightwalletd::wallet_grpc_test`] for more information.
#[tokio::test]
#[ignore]
#[cfg(feature = "lightwalletd-grpc-tests")]
async fn lwd_grpc_wallet() -> Result<()> {
    crate::common::lightwalletd::wallet_grpc_test::run().await
}
