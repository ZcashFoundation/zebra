use std::time::Duration;

use color_eyre::eyre::{eyre, Error, Result};
use tokio::time::timeout;

use zebra_chain::parameters::Network;
use zebra_rpc::server::OPENED_RPC_ENDPOINT_MSG;
use zebra_test::{args, prelude::*};

use crate::common::{
    config::{
        os_assigned_rpc_port_config, read_listen_addr_from_logs, require_live_peers, testdir,
        use_live_peers,
    },
    launch::{kill_and_assert_stopped, ZebradTestDirExt, LAUNCH_DELAY},
};

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn trusted_chain_sync_mainnet_finalized_tip_changes() -> Result<()> {
    let _init_guard = zebra_test::init();

    require_live_peers()?;

    let mut config = os_assigned_rpc_port_config(false, &Network::Mainnet)?;
    use_live_peers(&mut config);
    config.state.ephemeral = false;
    config.rpc.indexer_listen_addr = Some(std::net::SocketAddr::from(([127, 0, 0, 1], 0)));
    let test_dir = testdir()?.with_config(&mut config)?;

    let mut child = test_dir
        .spawn_child(args!["start"])?
        .with_timeout(LAUNCH_DELAY)?;

    // Both RPC endpoints are opened after the state database is initialized.
    let _ = read_listen_addr_from_logs(&mut child, OPENED_RPC_ENDPOINT_MSG)?;
    let indexer_listen_addr = read_listen_addr_from_logs(&mut child, OPENED_RPC_ENDPOINT_MSG)?;

    tracing::info!("starting read state with syncer");
    // Spawn a read state with the RPC syncer to check that it has the same best chain as Zebra
    let (_read_state, _latest_chain_tip, mut chain_tip_change, _sync_task) =
        zebra_rpc::sync::init_read_state_with_syncer(
            config.state,
            &config.network.network,
            indexer_listen_addr,
        )
        .await?
        .map_err(|err| eyre!(err))?;

    tracing::info!("waiting for finalized chain tip changes");

    timeout(
        Duration::from_secs(200),
        tokio::spawn(async move {
            for _ in 0..2 {
                chain_tip_change
                    .wait_for_tip_change()
                    .await
                    .map_err(|err| eyre!(err))?;
            }

            Ok::<(), Error>(())
        }),
    )
    .await???;

    kill_and_assert_stopped(child)
}
