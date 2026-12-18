//! Regtest peer synchronization across the NU8 funding stream handoff.

use std::{net::SocketAddr, time::Duration};

use color_eyre::eyre::{eyre, Result};
use serde_json::Value;
use tempfile::TempDir;
use zebra_chain::{
    block::{Hash, Height},
    parameters::{
        subsidy::{
            scheduled_block_subsidy,
            FundingStreamReceiver::{Deferred, FutureDevAndLegalDefenseFund, MajorGrants},
        },
        testnet::{
            ConfiguredActivationHeights, ConfiguredFundingStreamRecipient,
            ConfiguredFundingStreams, RegtestParameters,
        },
        Network, NetworkKind,
    },
    transaction::TransparentSigningKey,
    transparent::Address,
};
use zebra_node_services::rpc_client::RpcRequestClient;
use zebra_rpc::server::OPENED_RPC_ENDPOINT_MSG;
use zebra_test::{args, prelude::*};

use super::synced_to;
use crate::common::{
    config::{os_assigned_rpc_port_config, read_listen_addr_from_logs, testdir},
    launch::{wait_for_mempool_activation, ZebradTestDirExt},
    regtest::MiningRpcMethods,
};

/// A fresh peer syncs the last ZCG payout and the first FDLDF deposit, then follows
/// another block with both lockboxes funded.
#[tokio::test(flavor = "multi_thread")]
async fn peer_syncs_across_nu8_funding_handoff() -> Result<()> {
    let _test_guard = zebra_test::init();

    tokio::time::timeout(Duration::from_secs(180), async {
        let activation = 4;
        let zcg = Address::from_script_hash(NetworkKind::Testnet, [9; 20]);
        let network = handoff_network(activation, zcg);

        let (mining_node, miner, listen_addr) = start_miner(&network).await?;

        // Mine until activation height
        let mined = miner.generate(activation).await?;

        // Create second node
        let mut config = os_assigned_rpc_port_config(false, &network)?;
        config.network.initial_testnet_peers = [listen_addr.to_string()].into();
        config.network.peerset_initial_target_size = 1;

        let mut syncing_node = testdir()?
            .with_config(&mut config)?
            .spawn_child(args!["start"])?;
        let peer = RpcRequestClient::new(read_listen_addr_from_logs(
            &mut syncing_node,
            OPENED_RPC_ENDPOINT_MSG,
        )?);

        // Synchronize to activation height
        synced_to(&peer, activation).await?;

        let (deferred_total, fdldf_total) =
            check_handoff_coinbases(&peer, &network, activation, zcg).await?;
        let tip = *mined.last().expect("generate mined through NU8");
        for node in [&miner, &peer] {
            check_tip_pools(node, tip, deferred_total, fdldf_total).await?;
        }

        // Mine another block
        let mined = miner.generate(1).await?;

        // Synchronize second peer
        synced_to(&peer, activation + 1).await?;

        let subsidy = u64::from(scheduled_block_subsidy(Height(activation + 1), &network)?);
        for node in [&miner, &peer] {
            check_tip_pools(
                node,
                mined[0],
                deferred_total + subsidy * 12 / 100,
                fdldf_total + subsidy * 8 / 100,
            )
            .await?;
        }

        for mut node in [mining_node, syncing_node] {
            node.kill(false)?;
            node.wait_with_output()?.assert_was_killed()?;
        }

        Ok(())
    })
    .await?
}

/// Starts a mining node and returns its RPC client and peer listen address.
async fn start_miner(
    network: &Network,
) -> Result<(TestChild<TempDir>, RpcRequestClient, SocketAddr)> {
    let mut config = os_assigned_rpc_port_config(false, network)?;

    config.network.listen_addr = "127.0.0.1:0".parse()?;
    config.network.initial_testnet_peers = [].into();
    config.mempool.debug_enable_at_height = Some(0);
    config.mining.miner_address = Some(
        TransparentSigningKey::random()
            .address(network.kind())
            .into(),
    );

    let mut mining_node = testdir()?
        .with_config(&mut config)?
        .spawn_child(args!["start"])?;
    let listen_addr =
        read_listen_addr_from_logs(&mut mining_node, "Opened Zcash protocol endpoint at")?;
    let miner = RpcRequestClient::new(read_listen_addr_from_logs(
        &mut mining_node,
        OPENED_RPC_ENDPOINT_MSG,
    )?);

    wait_for_mempool_activation(&miner).await?;

    Ok((mining_node, miner, listen_addr))
}

/// Checks the last ZCG payout and first FDLDF deposit and returns the expected pool balances.
async fn check_handoff_coinbases(
    peer: &RpcRequestClient,
    network: &Network,
    activation: u32,
    zcg: Address,
) -> Result<(u64, u64)> {
    // Funding starts exactly one block before the handoff.
    let mut deferred_total = 0;
    let mut fdldf_total = 0;

    for height in activation - 1..=activation {
        let block = peer
            .get_block(i32::try_from(height)?)
            .await
            .map_err(|err| eyre!(err))?
            .ok_or_else(|| eyre!("peer is missing block {height}"))?;

        let coinbase = &block.transactions[0];
        let subsidy = u64::from(scheduled_block_subsidy(Height(height), network)?);
        let deferred = subsidy * 12 / 100;
        let share = subsidy * 8 / 100;

        deferred_total += deferred;

        let zcg_payments: Vec<_> = coinbase
            .outputs()
            .iter()
            .filter(|output| output.lock_script == zcg.script())
            .map(|output| u64::from(output.value))
            .collect();

        if height < activation {
            assert_eq!(zcg_payments, [share]);
        } else {
            assert!(zcg_payments.is_empty());

            let deposits = coinbase
                .coinbase_bundle()
                .expect("NU8 block template uses V7")
                .lockbox_deposits()
                .iter()
                .map(|(id, value)| (id.to_u64(), u64::from(*value)))
                .collect::<Vec<_>>();

            assert_eq!(deposits, [(0, deferred), (1, share)]);
            fdldf_total += share;
        }
    }

    Ok((deferred_total, fdldf_total))
}

/// Configures a single ZCG payout followed by two FDLDF deposits, with Deferred in both groups.
fn handoff_network(activation: u32, zcg: Address) -> Network {
    let deferred = ConfiguredFundingStreamRecipient {
        receiver: Deferred,
        numerator: 12,
        addresses: None,
    };

    Network::new_regtest(RegtestParameters {
        activation_heights: ConfiguredActivationHeights {
            nu7: Some(1),
            nu8: Some(activation),
            ..Default::default()
        },
        funding_streams: Some(vec![
            ConfiguredFundingStreams {
                height_range: Some(Height(activation - 1)..Height(activation)),
                recipients: Some(vec![
                    ConfiguredFundingStreamRecipient {
                        receiver: MajorGrants,
                        numerator: 8,
                        addresses: Some(vec![zcg.to_string()]),
                    },
                    deferred.clone(),
                ]),
            },
            ConfiguredFundingStreams {
                height_range: Some(Height(activation)..Height(activation + 2)),
                recipients: Some(vec![
                    ConfiguredFundingStreamRecipient::new_for(FutureDevAndLegalDefenseFund),
                    deferred,
                ]),
            },
        ]),
        ..Default::default()
    })
}

/// Checks both named pool balances in integer zatoshis at the expected chain tip.
async fn check_tip_pools(
    client: &RpcRequestClient,
    tip: Hash,
    deferred: u64,
    fdldf: u64,
) -> Result<()> {
    let info: Value = client
        .json_result_from_call("getblockchaininfo", "[]")
        .await
        .map_err(|err| eyre!(err))?;

    assert_eq!(info["bestblockhash"], tip.to_string());

    let pools = info["valuePools"]
        .as_array()
        .expect("valuePools is an array");

    for (id, expected) in [("lockbox", deferred), ("fdldf", fdldf)] {
        let pool = pools
            .iter()
            .find(|pool| pool["id"] == id)
            .ok_or_else(|| eyre!("missing {id} pool at {tip}"))?;

        assert_eq!(
            pool["chainValueZat"].as_u64(),
            Some(expected),
            "{id} at {tip}"
        );
    }

    Ok(())
}
