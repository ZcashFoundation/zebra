use std::time::Duration;

use color_eyre::eyre::Result;
use zebra_chain::parameters::Network::Mainnet;
use zebra_node_services::rpc_client::RpcRequestClient;
use zebra_rpc::server::OPENED_RPC_ENDPOINT_MSG;
use zebra_test::{args, prelude::*};

use crate::common::{
    config::{
        os_assigned_rpc_port_config, read_listen_addr_from_logs, require_live_peers, testdir,
        use_live_peers,
    },
    launch::{wait_for_outbound_peer, ZebradTestDirExt},
};

/// The maximum startup observation time for a completed live Mainnet peer handshake.
const LIVE_PEER_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(120);

/// Check that `zebrad` resolves the default DNS seeders and completes a handshake with at least
/// one live Mainnet peer before the startup deadline.
#[tokio::test]
#[ignore]
async fn live_mainnet_peer_handshake() -> Result<()> {
    let _init_guard = zebra_test::init();

    require_live_peers()?;

    let mut config = os_assigned_rpc_port_config(false, &Mainnet)?;
    use_live_peers(&mut config);

    let mut child = testdir()?
        .with_config(&mut config)?
        .spawn_child(args!["start"])?
        .with_timeout(LIVE_PEER_HANDSHAKE_TIMEOUT)?;

    let deadline = child
        .deadline()
        .expect("the child observation timeout was configured");
    let rpc_address = read_listen_addr_from_logs(&mut child, OPENED_RPC_ENDPOINT_MSG)?;
    let rpc_client = RpcRequestClient::new(rpc_address);
    let peer_result =
        tokio::time::timeout_at(deadline.into(), wait_for_outbound_peer(&rpc_client)).await;

    child.kill(false)?;
    let output = child.wait_with_output()?;
    output.assert_was_killed()?;

    assert_with_context!(
        matches!(&peer_result, Ok(Ok(_))),
        &output,
        "no live Mainnet handshake was observed before the startup deadline: {peer_result:?}"
    );

    Ok(())
}
