use std::{sync::Arc, time::Duration};

use color_eyre::eyre::{eyre, Result};
use tokio::time::timeout;
use tower::ServiceExt;

use zebra_chain::{
    block::{self, genesis::regtest_genesis_block, Block, ChainHistoryBlockTxAuthCommitmentHash},
    chain_tip::ChainTip,
    parameters::{testnet::ConfiguredActivationHeights, Network, NetworkUpgrade},
    primitives::byte_array::increment_big_endian,
    serialization::BytesInDisplayOrder,
};
use zebra_node_services::rpc_client::RpcRequestClient;
use zebra_rpc::{methods::GetBlockHashResponse, server::OPENED_RPC_ENDPOINT_MSG};
use zebra_state::{
    ChainTipChange, GetBlockTemplateChainInfo, LatestChainTip, ReadRequest, ReadResponse,
    ReadStateService, Request, Response, State,
};
use zebra_test::{args, prelude::*};

use crate::common::{
    config::{os_assigned_rpc_port_config, read_listen_addr_from_logs, testdir},
    launch::{
        kill_and_assert_stopped, wait_for_mempool_activation, ZebradTestDirExt, LAUNCH_DELAY,
    },
    regtest::MiningRpcMethods,
};

const TIP_CHANGE_TIMEOUT: Duration = Duration::from_secs(10);

#[tokio::test(flavor = "multi_thread")]
async fn trusted_chain_sync_handles_forks_correctly() -> Result<()> {
    let _init_guard = zebra_test::init();

    let net = Network::new_regtest(
        ConfiguredActivationHeights {
            nu5: Some(100),
            ..Default::default()
        }
        .into(),
    );
    let mut config = os_assigned_rpc_port_config(false, &net)?;

    config.network.cache_dir = false.into();
    config.state.ephemeral = false;
    config.rpc.indexer_listen_addr = Some(std::net::SocketAddr::from(([127, 0, 0, 1], 0)));

    let test_dir = testdir()?.with_config(&mut config)?;
    let mut child = test_dir
        .spawn_child(args!["start"])?
        .with_timeout(LAUNCH_DELAY)?;

    let rpc_address = read_listen_addr_from_logs(&mut child, OPENED_RPC_ENDPOINT_MSG)?;
    let indexer_listen_addr = read_listen_addr_from_logs(&mut child, OPENED_RPC_ENDPOINT_MSG)?;

    let rpc_client = RpcRequestClient::new(rpc_address);
    wait_for_mempool_activation(&rpc_client).await?;

    tracing::info!("starting read state with syncer");
    // Spawn a read state with the RPC syncer to check that it has the same best chain as Zebra
    let (read_state, _latest_chain_tip, mut chain_tip_change, _sync_task) =
        zebra_rpc::sync::init_read_state_with_syncer(
            config.state,
            &config.network.network,
            indexer_listen_addr,
        )
        .await?
        .map_err(|err| eyre!(err))?;

    let blocks = mine_and_observe_tip_changes(&rpc_client, &net, &mut chain_tip_change).await?;
    assert_read_state_blocks(&rpc_client, &read_state, &blocks).await?;

    let blocks =
        submit_fork_and_observe_reset(&rpc_client, &net, &mut chain_tip_change, blocks).await?;
    assert_read_state_blocks(&rpc_client, &read_state, &blocks).await?;

    kill_and_assert_stopped(child)
}

async fn mine_and_observe_tip_changes(
    rpc_client: &RpcRequestClient,
    net: &Network,
    chain_tip_change: &mut ChainTipChange,
) -> Result<Vec<Block>> {
    tracing::info!("waiting for first chain tip change");

    // Wait for Zebrad to start up
    let tip_action = timeout(LAUNCH_DELAY, chain_tip_change.wait_for_tip_change()).await??;
    assert!(
        tip_action.is_reset(),
        "first tip action should be a reset for the genesis block"
    );

    tracing::info!("got genesis chain tip change, submitting more blocks ..");

    let mut blocks = Vec::new();
    for _ in 0..10 {
        let (block, height) = rpc_client.block_from_template(net).await?;

        rpc_client.submit_block(block.clone()).await?;

        blocks.push(block);
        let tip_action =
            timeout(TIP_CHANGE_TIMEOUT, chain_tip_change.wait_for_tip_change()).await??;

        assert_eq!(
            tip_action.best_tip_height(),
            height,
            "tip action height should match block submission"
        );
    }

    Ok(blocks)
}

async fn assert_read_state_blocks(
    rpc_client: &RpcRequestClient,
    read_state: &ReadStateService,
    blocks: &[Block],
) -> Result<()> {
    tracing::info!("checking that read state has the new non-finalized best chain blocks");
    for expected_block in blocks {
        let height = expected_block.coinbase_height().unwrap();
        let zebra_block = rpc_client
            .get_block(i32::try_from(height.0)?)
            .await
            .map_err(|err| eyre!(err))?
            .expect("Zebra test child should have the expected block");

        assert_eq!(
            zebra_block.as_ref(),
            expected_block,
            "Zebra should have the same block"
        );

        let ReadResponse::Block(read_state_block) = read_state
            .clone()
            .oneshot(ReadRequest::Block(height.into()))
            .await
            .map_err(|err| eyre!(err))?
        else {
            unreachable!("unexpected read response to a block request")
        };

        assert_eq!(
            zebra_block,
            read_state_block.expect("read state should have the block"),
            "read state should have the same block"
        );
    }

    Ok(())
}

async fn submit_fork_and_observe_reset(
    rpc_client: &RpcRequestClient,
    net: &Network,
    chain_tip_change: &mut ChainTipChange,
    mut blocks: Vec<Block>,
) -> Result<Vec<Block>> {
    tracing::info!("getting next block template");
    let (block_11, _) = rpc_client.block_from_template(net).await?;
    blocks.push(block_11);
    let fork_candidates = blocks.split_off(5);

    tracing::info!("creating populated state");
    let genesis_block = regtest_genesis_block();
    let (fork_state, fork_read_state, fork_tip, _fork_tip_change) = zebra_state::populated_state(
        std::iter::once(genesis_block).chain(blocks.iter().cloned().map(Arc::new)),
        net,
    )
    .await;

    tracing::info!("attempting to trigger a best chain change");
    for mut block in fork_candidates {
        let block_hash =
            commit_fork_candidate(&fork_state, &fork_read_state, net, &mut block).await?;

        assert!(
            chain_tip_change.last_tip_change().is_none(),
            "there should be no tip change until the last block is submitted"
        );

        rpc_client.submit_block(block.clone()).await?;
        blocks.push(block);
        let best_block_hash: GetBlockHashResponse = rpc_client
            .json_result_from_call("getbestblockhash", "[]")
            .await
            .map_err(|err| eyre!(err))?;

        if block_hash == best_block_hash.hash() {
            break;
        }
    }

    assert_fork_tip_reset(chain_tip_change, &fork_tip).await?;
    Ok(blocks)
}

async fn commit_fork_candidate(
    fork_state: &impl State,
    fork_read_state: &ReadStateService,
    net: &Network,
    block: &mut Block,
) -> Result<block::Hash> {
    let ReadResponse::ChainInfo(chain_info) = fork_read_state
        .clone()
        .oneshot(ReadRequest::ChainInfo)
        .await
        .map_err(|err| eyre!(err))?
    else {
        unreachable!("wrong response variant");
    };

    rewrite_fork_block_header(block, net, &chain_info)?;

    let Response::Committed(block_hash) = fork_state
        .clone()
        .oneshot(Request::CommitSemanticallyVerifiedBlock(
            Arc::new(block.clone()).into(),
        ))
        .await
        .map_err(|err| eyre!(err))?
    else {
        unreachable!("wrong response variant");
    };

    Ok(block_hash)
}

fn rewrite_fork_block_header(
    block: &mut Block,
    net: &Network,
    chain_info: &GetBlockTemplateChainInfo,
) -> Result<()> {
    let height = block.coinbase_height().unwrap();
    let auth_root = block.auth_data_root();
    let hist_root = chain_info.chain_history_root.unwrap_or_default();
    let header = Arc::make_mut(&mut block.header);

    header.commitment_bytes = match NetworkUpgrade::current(net, height) {
        NetworkUpgrade::Canopy => hist_root.bytes_in_serialized_order(),
        NetworkUpgrade::Nu5
        | NetworkUpgrade::Nu6
        | NetworkUpgrade::Nu6_1
        | NetworkUpgrade::Nu6_2
        | NetworkUpgrade::Nu6_3
        | NetworkUpgrade::Nu7
        | NetworkUpgrade::Nu8
        | NetworkUpgrade::Nu9 => {
            ChainHistoryBlockTxAuthCommitmentHash::from_commitments(&hist_root, &auth_root)
                .bytes_in_serialized_order()
        }
        #[cfg(zcash_unstable = "zfuture")]
        NetworkUpgrade::ZFuture => {
            ChainHistoryBlockTxAuthCommitmentHash::from_commitments(&hist_root, &auth_root)
                .bytes_in_serialized_order()
        }
        NetworkUpgrade::Genesis
        | NetworkUpgrade::BeforeOverwinter
        | NetworkUpgrade::Overwinter
        | NetworkUpgrade::Sapling
        | NetworkUpgrade::Blossom
        | NetworkUpgrade::Heartwood => Err(eyre!(
            "Zebra does not support generating pre-Canopy block templates"
        ))?,
    }
    .into();

    increment_big_endian(header.nonce.as_mut());

    header.previous_block_hash = chain_info.tip_hash;

    Ok(())
}

async fn assert_fork_tip_reset(
    chain_tip_change: &mut ChainTipChange,
    fork_tip: &LatestChainTip,
) -> Result<()> {
    tracing::info!("newly submitted blocks are in the best chain, checking for reset");
    let tip_action = timeout(LAUNCH_DELAY, chain_tip_change.wait_for_tip_change()).await??;
    let (expected_height, expected_hash) = fork_tip
        .best_tip_height_and_hash()
        .expect("should have a chain tip");
    assert!(tip_action.is_reset(), "tip action should be reset");
    assert_eq!(
        tip_action.best_tip_hash_and_height(),
        (expected_hash, expected_height),
        "tip action hashes and heights should match"
    );

    Ok(())
}
