//! A shielded pool freeze on real Regtest nodes: a node with a freeze height rejects the blocks of
//! a miner that doesn't apply the freeze, follows them without making them part of its chain, and
//! warns its operator.

use std::time::Duration;

use color_eyre::eyre::{eyre, Result};

use zebra_chain::{
    block::{Block, Height},
    parameters::{testnet::ConfiguredActivationHeights, Network},
    shielded_pool::ShieldedPool,
};
use zebra_node_services::rpc_client::RpcRequestClient;
use zebra_rpc::{
    config::mining::{default_miner_address, MinerAddressType},
    server::OPENED_RPC_ENDPOINT_MSG,
};
use zebra_test::{args, prelude::*};

use crate::common::{
    config::{os_assigned_rpc_port_config, read_listen_addr_from_logs, testdir},
    launch::{wait_for_mempool_activation, ZebradTestDirExt},
    regtest::MiningRpcMethods,
};

/// The height from which the freezing node freezes the Sapling pool.
const FREEZE_HEIGHT: u32 = 3;

/// The height of the last block that the miner mines.
///
/// The freezing node warns when the miner's chain is 10 blocks ahead of its own, which ends
/// below the freeze height.
const LAST_HEIGHT: u32 = FREEZE_HEIGHT + 11;

/// How long the test waits for a node to log a line.
const LOG_TIMEOUT: Duration = Duration::from_secs(120);

/// A miner without the freeze mines blocks whose coinbase transactions pay into the Sapling pool.
/// A node that freezes the Sapling pool accepts those blocks below its freeze height. From the
/// freeze height, it rejects each of them after verifying it, keeps its own chain, doesn't serve
/// the rejected blocks, and warns that other nodes are building on a block that it rejects.
#[tokio::test(flavor = "multi_thread")]
async fn node_rejects_and_follows_blocks_in_a_frozen_pool() -> Result<()> {
    let _init_guard = zebra_test::init();

    tokio::time::timeout(Duration::from_secs(600), async {
        let network = Network::new_regtest(
            ConfiguredActivationHeights {
                nu5: Some(1),
                ..Default::default()
            }
            .into(),
        );

        // The miner pays its block rewards to a Sapling address, and has no freeze height.
        let mut miner_config = os_assigned_rpc_port_config(false, &network)?;
        miner_config.mempool.debug_enable_at_height = Some(0);
        miner_config.mining.miner_address =
            Some(default_miner_address(network.kind(), &MinerAddressType::Sapling).parse()?);
        let mut miner = testdir()?
            .with_config(&mut miner_config)?
            .spawn_child(args!["start"])?
            .with_timeout(LOG_TIMEOUT)?;
        let miner_client = RpcRequestClient::new(read_listen_addr_from_logs(
            &mut miner,
            OPENED_RPC_ENDPOINT_MSG,
        )?);
        wait_for_mempool_activation(&miner_client).await?;
        // Mine one block at a time, and try again if a template fails: building a shielded
        // coinbase transaction takes long enough for the template's clock check to fail when
        // the machine is busy or adjusts its clock.
        let mut failures = 0;
        while miner_client.blockchain_info().await?.blocks() < Height(LAST_HEIGHT) {
            if let Err(error) = miner_client.generate(1).await {
                failures += 1;
                if failures > 10 {
                    return Err(error);
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }

        // The freezing node isn't connected to the miner: the test gives it the miner's blocks.
        let mut freezing_config = os_assigned_rpc_port_config(false, &network)?;
        freezing_config.mempool.debug_enable_at_height = Some(0);
        freezing_config
            .consensus
            .shielded_pool_freeze_heights
            .sapling = Some(Height(FREEZE_HEIGHT));
        let mut freezing = testdir()?
            .with_config(&mut freezing_config)?
            .spawn_child(args!["start"])?
            .with_timeout(LOG_TIMEOUT)?;
        let freezing_client = RpcRequestClient::new(read_listen_addr_from_logs(
            &mut freezing,
            OPENED_RPC_ENDPOINT_MSG,
        )?);
        wait_for_mempool_activation(&freezing_client).await?;

        for height in 1..=LAST_HEIGHT {
            let block = miner_client
                .get_block(height.try_into()?)
                .await
                .map_err(|error| eyre!(error))?
                .ok_or_else(|| eyre!("the miner has block {height}"))?;
            assert!(
                block.transactions[0].uses_shielded_pool(ShieldedPool::Sapling),
                "the coinbase transaction of block {height} pays into the Sapling pool"
            );

            let result = freezing_client.submit_block(Block::clone(&block)).await;
            if height < FREEZE_HEIGHT {
                result?;
            } else {
                assert!(
                    result.is_err(),
                    "block {height} is at or above the freeze height, or on top of a block that is"
                );
            }
        }

        // The freezing node's chain ends below the freeze height, and it doesn't serve the blocks
        // that it rejected.
        assert_eq!(
            freezing_client.blockchain_info().await?.blocks(),
            Height(FREEZE_HEIGHT - 1)
        );
        for height in [FREEZE_HEIGHT, LAST_HEIGHT] {
            // A missing block is an error, or no block, depending on the height.
            let served = freezing_client.get_block(height.try_into()?).await;
            assert!(
                !matches!(served, Ok(Some(_))),
                "the freezing node doesn't serve block {height}"
            );
        }

        // It followed the miner's chain, which is now far enough ahead for the warning.
        freezing.expect_stdout_line_matches(
            "other nodes are building on a block that this node rejects because of a shielded \
             pool freeze",
        )?;

        // It can still mine on its own chain, without paying into the frozen pool: its miner
        // address is the default transparent one.
        let (block, height) = freezing_client.block_from_template(&network).await?;
        assert_eq!(height, Height(FREEZE_HEIGHT));
        assert!(!block.transactions[0].uses_shielded_pool(ShieldedPool::Sapling));
        freezing_client.submit_block(block).await?;
        assert_eq!(
            freezing_client.blockchain_info().await?.blocks(),
            Height(FREEZE_HEIGHT)
        );

        for mut child in [miner, freezing] {
            child.kill(false)?;
            child
                .wait_with_output()?
                .assert_failure()?
                .assert_was_killed()?;
        }

        Ok(())
    })
    .await?
}
