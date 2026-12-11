//! Tests that start from the `tip_lwd` disk, which holds a Zebra tip state and a lightwalletd cache.

use color_eyre::eyre::Result;

use crate::common::{lightwalletd::lwd_integration_test, test_type::TestType::UpdateCachedState};

/// Make sure `lightwalletd` can sync from Zebra, in update sync mode.
///
/// Requires `lightwalletd` on PATH and live Mainnet peers.
#[test]
#[ignore = "needs a chain disk and lightwalletd"]
fn lwd_sync_update() -> Result<()> {
    lwd_integration_test(UpdateCachedState)
}

/// Test sending transactions using a lightwalletd instance connected to a zebrad instance.
///
/// See [`crate::common::lightwalletd::send_transaction_test`] for more information.
#[tokio::test]
#[ignore = "needs a chain disk and lightwalletd"]
async fn lwd_rpc_send_tx() -> Result<()> {
    crate::common::lightwalletd::send_transaction_test::run().await
}

/// Test all the rpc methods a wallet connected to lightwalletd can call.
///
/// See [`crate::common::lightwalletd::wallet_grpc_test`] for more information.
#[tokio::test]
#[ignore = "needs a chain disk and lightwalletd"]
async fn lwd_grpc_wallet() -> Result<()> {
    crate::common::lightwalletd::wallet_grpc_test::run().await
}
