//! End-to-end checks of V7 transactions ([ZIP 248]) on running Regtest nodes, across the NU8
//! activation height.
//!
//! [ZIP 248]: https://zips.z.cash/zip-0248

mod funding_handoff;

use std::time::Duration;

use color_eyre::eyre::{eyre, Result};

use zebra_chain::{
    amount::Amount,
    block::{Block, Height},
    parameters::{testnet::ConfiguredActivationHeights, Network, NetworkUpgrade},
    serialization::ZcashSerialize as _,
    transaction::{Transaction, TransparentSigningKey},
    transparent,
};
use zebra_node_services::rpc_client::RpcRequestClient;
use zebra_rpc::server::{error::LegacyCode, OPENED_RPC_ENDPOINT_MSG};
use zebra_test::{args, prelude::*};

use super::nu7::{mempool, send};
use crate::common::{
    config::{os_assigned_rpc_port_config, read_listen_addr_from_logs, testdir},
    launch::{wait_for_mempool_activation, ZebradTestDirExt},
    regtest::MiningRpcMethods,
};

/// The NU8 activation height: the coinbase transaction of block 1 can be spent in the block
/// before it.
const NU8: u32 = transparent::MIN_TRANSPARENT_COINBASE_MATURITY + 3;

/// Sends `tx` with `sendrawtransaction`, which must refuse it as invalid, and returns the
/// error's message.
async fn refused(client: &RpcRequestClient, tx: &Transaction) -> Result<String> {
    let data = hex::encode(tx.zcash_serialize_to_vec()?);
    let response: serde_json::Value = serde_json::from_str(
        &client
            .text_from_call("sendrawtransaction", format!(r#"["{data}"]"#))
            .await?,
    )?;
    assert_eq!(
        response["error"]["code"],
        i32::from(LegacyCode::Verify),
        "{response}"
    );

    Ok(response["error"]["message"].to_string())
}

/// Returns the transaction IDs in the node's mempool.
async fn mempool_now(client: &RpcRequestClient) -> Result<Vec<String>> {
    client
        .json_result_from_call("getrawmempool", "[]")
        .await
        .map_err(|err| eyre!(err))
}

/// Returns the next block template as a block, once it has `tx`, which must be in the mempool.
async fn template_with(
    client: &RpcRequestClient,
    network: &Network,
    tx: &Transaction,
) -> Result<(Block, Height)> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let (block, height) = client.block_from_template(network).await?;
            if block
                .transactions
                .iter()
                .any(|candidate| candidate.hash() == tx.hash())
            {
                assert_eq!(block.transactions[0].version(), 7, "the coinbase is V7");
                return Ok((block, height));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| eyre!("the block template did not include the mempool's transaction"))?
}

/// Waits until the node's best chain reaches `height`.
async fn synced_to(client: &RpcRequestClient, height: u32) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            if let Ok(info) = client.blockchain_info().await {
                if info.blocks().0 >= height {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| eyre!("the node did not sync to height {height}"))
}

/// Checks that the node's state has `tx` as a V7 transaction in the block at `height`.
async fn state_has(client: &RpcRequestClient, tx: &Transaction, height: u32) -> Result<()> {
    let mined: serde_json::Value = client
        .json_result_from_call("getrawtransaction", format!(r#"["{}", 1]"#, tx.hash()))
        .await
        .map_err(|err| eyre!(err))?;
    assert_eq!(mined["height"], height, "{mined}");
    assert_eq!(mined["version"], 7, "{mined}");
    assert_eq!(
        mined["hex"],
        hex::encode(tx.zcash_serialize_to_vec()?),
        "{mined}"
    );

    Ok(())
}

/// A node refuses a signed V7 transaction in its mempool before NU8. From NU8 it accepts the
/// same transaction, puts it in a block template, and accepts and commits the mined block. A
/// second node then downloads and verifies the chain from the first one, and a later block with
/// another V7 transaction once the first node has mined it.
///
/// The V7 transactions spend a real coinbase output, except the last one, which spends an output
/// of the first one that was mined. All of them carry real P2PKH signatures.
#[tokio::test(flavor = "multi_thread")]
async fn v7_transaction_is_refused_before_nu8_and_mined_from_nu8() -> Result<()> {
    let _init_guard = zebra_test::init();
    tokio::time::timeout(Duration::from_secs(300), async {
        let network = Network::new_regtest(
            ConfiguredActivationHeights {
                nu7: Some(1),
                nu8: Some(NU8),
                ..Default::default()
            }
            .into(),
        );
        let key = TransparentSigningKey::random();
        let miner_address = key.address(network.kind());

        // The first node mines. Its P2P address is read before the second node is configured.
        let mut config = os_assigned_rpc_port_config(false, &network)?;
        config.network.listen_addr = "127.0.0.1:0".parse()?;
        config.network.initial_testnet_peers = [].into();
        config.mempool.debug_enable_at_height = Some(0);
        config.mining.miner_address = Some(miner_address.into());
        let mut node = testdir()?
            .with_config(&mut config)?
            .spawn_child(args!["start"])?;
        let p2p_address =
            read_listen_addr_from_logs(&mut node, "Opened Zcash protocol endpoint at")?;
        let client = RpcRequestClient::new(read_listen_addr_from_logs(
            &mut node,
            OPENED_RPC_ENDPOINT_MSG,
        )?);
        wait_for_mempool_activation(&client).await?;

        // Mine a coinbase to the key at height 1, and blocks until the next one is the last
        // block before NU8, where that coinbase is mature.
        client.generate(NU8 - 2).await?;
        let block_1 = client
            .get_block(1)
            .await
            .map_err(|err| eyre!(err))?
            .ok_or_else(|| eyre!("block 1 must exist after generate"))?;
        let coinbase = &block_1.transactions[0];
        let (index, coinbase_output) = coinbase
            .outputs()
            .into_iter()
            .enumerate()
            .find(|(_, output)| output.lock_script == miner_address.script())
            .ok_or_else(|| eyre!("the coinbase must pay the configured miner address"))?;
        let coinbase_outpoint = transparent::OutPoint {
            hash: coinbase.hash(),
            index: u32::try_from(index)?,
        };

        let send_amount = Amount::try_from(100_000_000)?;
        let v7_for = |height: u32| {
            Transaction::signed_transparent_v7(
                &network,
                Height(height),
                &key,
                &[(coinbase_outpoint, coinbase_output.clone())],
                &[(miner_address, send_amount)],
            )
            .map_err(|err| eyre!(err))
        };
        let v7 = v7_for(NU8)?;
        assert_eq!(v7.version(), 7);
        assert_eq!(v7.network_upgrade(), Some(NetworkUpgrade::Nu8));

        // Before NU8, the mempool refuses the V7 transaction, and the next block template has no
        // transaction from it.
        let error = refused(&client, &v7).await?;
        assert!(
            error.contains("transaction uses an incorrect consensus branch id"),
            "{error}"
        );
        assert_eq!(mempool_now(&client).await?, Vec::<String>::new());
        let (last_nu7_block, height) = client.block_from_template(&network).await?;
        assert_eq!(height, Height(NU8 - 1));
        assert_eq!(last_nu7_block.transactions.len(), 1);
        client.submit_block(last_nu7_block).await?;

        // From NU8, the mempool accepts the transaction that it refused one block earlier. The
        // node also sends a refused RPC transaction again by itself from time to time, so the
        // mempool can already have the transaction, or be checking it.
        if let Err(error) = send(&client, &v7).await {
            assert!(
                [
                    "transaction already exists in mempool",
                    "transaction dropped because it is already queued for download"
                ]
                .iter()
                .any(|message| error.to_string().contains(message)),
                "unexpected transaction admission error: {error:?}",
            );
        }
        mempool(&client, &[v7.hash()]).await?;

        let (block, height) = template_with(&client, &network, &v7).await?;
        assert_eq!(height, Height(NU8));
        assert_eq!(block.transactions.len(), 2);
        assert_eq!(block.transactions[1].hash(), v7.hash());
        client.submit_block(block).await?;
        mempool(&client, &[]).await?;
        state_has(&client, &v7, NU8).await?;

        // A second node downloads the chain from the first one and verifies all of it, so it
        // only gets to the tip if it accepts the block with the V7 transaction.
        let mut peer_config = os_assigned_rpc_port_config(false, &network)?;
        peer_config.network.initial_testnet_peers = [p2p_address.to_string()].into();
        peer_config.network.peerset_initial_target_size = 1;
        let mut peer_node = testdir()?
            .with_config(&mut peer_config)?
            .spawn_child(args!["start"])?;
        let peer = RpcRequestClient::new(read_listen_addr_from_logs(
            &mut peer_node,
            OPENED_RPC_ENDPOINT_MSG,
        )?);
        synced_to(&peer, NU8).await?;
        state_has(&peer, &v7, NU8).await?;

        // The first node mines another V7 transaction, which spends an output of the first one.
        // The second node is at the tip by then, so it gets that block as a new block from its
        // peer, by gossip or in its next sync.
        let next_v7 = Transaction::signed_transparent_v7(
            &network,
            Height(NU8 + 1),
            &key,
            &[(
                transparent::OutPoint {
                    hash: v7.hash(),
                    index: 0,
                },
                v7.outputs()[0].clone(),
            )],
            &[],
        )
        .map_err(|err| eyre!(err))?;
        send(&client, &next_v7).await?;
        mempool(&client, &[next_v7.hash()]).await?;
        let (block, height) = template_with(&client, &network, &next_v7).await?;
        assert_eq!(height, Height(NU8 + 1));
        client.submit_block(block).await?;
        synced_to(&peer, NU8 + 1).await?;
        state_has(&peer, &next_v7, NU8 + 1).await?;

        for mut node in [node, peer_node] {
            node.kill(false)?;
            let output = node.wait_with_output()?;
            output.assert_was_killed()?;
            output.assert_failure()?;
        }
        Ok(())
    })
    .await?
}

/// A V7 transaction that was mined from NU8 survives reorgs across the NU8 activation height.
///
/// When the best chain drops below the last block before NU8, the mempool drops the V7
/// transaction that it has, and refuses the one that was mined. On the new branch, it accepts
/// the mined one again from NU8, and a block with it is committed. The node then switches back
/// to the first branch, which has more work, and keeps mining V7 transactions on it.
#[tokio::test(flavor = "multi_thread")]
async fn v7_transaction_is_mined_again_after_a_reorg_across_nu8() -> Result<()> {
    let _init_guard = zebra_test::init();
    tokio::time::timeout(Duration::from_secs(300), async {
        let network = Network::new_regtest(
            ConfiguredActivationHeights {
                nu7: Some(1),
                nu8: Some(NU8),
                ..Default::default()
            }
            .into(),
        );
        let key = TransparentSigningKey::random();
        let miner_address = key.address(network.kind());
        let mut config = os_assigned_rpc_port_config(false, &network)?;
        config.network.initial_testnet_peers = [].into();
        config.mempool.debug_enable_at_height = Some(0);
        config.mining.miner_address = Some(miner_address.into());
        let mut node = testdir()?
            .with_config(&mut config)?
            .spawn_child(args!["start"])?;
        let client = RpcRequestClient::new(read_listen_addr_from_logs(
            &mut node,
            OPENED_RPC_ENDPOINT_MSG,
        )?);
        wait_for_mempool_activation(&client).await?;

        // The last block before NU8 is the last one of these.
        let hashes = client.generate(NU8 - 1).await?;
        let last_nu7_block = hashes[hashes.len() - 1];
        let block_1 = client
            .get_block(1)
            .await
            .map_err(|err| eyre!(err))?
            .ok_or_else(|| eyre!("block 1 must exist after generate"))?;
        let coinbase = &block_1.transactions[0];
        let (index, coinbase_output) = coinbase
            .outputs()
            .into_iter()
            .enumerate()
            .find(|(_, output)| output.lock_script == miner_address.script())
            .ok_or_else(|| eyre!("the coinbase must pay the configured miner address"))?;
        let v7_spend = |height: u32, hash, index, output, outputs: &[_]| {
            Transaction::signed_transparent_v7(
                &network,
                Height(height),
                &key,
                &[(transparent::OutPoint { hash, index }, output)],
                outputs,
            )
            .map_err(|err| eyre!(err))
        };
        let v7 = v7_spend(
            NU8,
            coinbase.hash(),
            u32::try_from(index)?,
            coinbase_output,
            &[(miner_address, Amount::try_from(100_000_000)?)],
        )?;
        let next_v7 = v7_spend(NU8 + 2, v7.hash(), 0, v7.outputs()[0].clone(), &[])?;

        // The first branch: the V7 transaction is mined in the NU8 activation block, and
        // another one, which spends its output, is in the mempool one block later.
        send(&client, &v7).await?;
        mempool(&client, &[v7.hash()]).await?;
        let (block, height) = template_with(&client, &network, &v7).await?;
        assert_eq!(height, Height(NU8));
        client.submit_block(block).await?;
        mempool(&client, &[]).await?;
        client.generate(1).await?;
        send(&client, &next_v7).await?;
        mempool(&client, &[next_v7.hash()]).await?;

        // The best chain ends two blocks before NU8, so the next block is not a NU8 block.
        let _: serde_json::Value = client
            .json_result_from_call("invalidateblock", format!(r#"["{last_nu7_block}"]"#))
            .await
            .map_err(|err| eyre!(err))?;
        assert_eq!(client.blockchain_info().await?.blocks(), Height(NU8 - 2));
        mempool(&client, &[]).await?;
        let error = refused(&client, &v7).await?;
        assert!(
            error.contains("transaction uses an incorrect consensus branch id"),
            "{error}"
        );

        // The second branch: its blocks have other times, so they have other hashes.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let other_nu7_block = client.generate(1).await?[0];
        assert_ne!(other_nu7_block, last_nu7_block);
        // The node also sends a refused RPC transaction again by itself, so the mempool can
        // already have it.
        let _ = send(&client, &v7).await;
        mempool(&client, &[v7.hash()]).await?;
        let (block, height) = template_with(&client, &network, &v7).await?;
        assert_eq!(height, Height(NU8));
        client.submit_block(block).await?;
        state_has(&client, &v7, NU8).await?;

        // The first branch has one more block, so it becomes the best chain again.
        let _: serde_json::Value = client
            .json_result_from_call("reconsiderblock", format!(r#"["{last_nu7_block}"]"#))
            .await
            .map_err(|err| eyre!(err))?;
        synced_to(&client, NU8 + 1).await?;
        state_has(&client, &v7, NU8).await?;
        let _ = send(&client, &next_v7).await;
        mempool(&client, &[next_v7.hash()]).await?;
        let (block, height) = template_with(&client, &network, &next_v7).await?;
        assert_eq!(height, Height(NU8 + 2));
        client.submit_block(block).await?;
        state_has(&client, &next_v7, NU8 + 2).await?;

        node.kill(false)?;
        let output = node.wait_with_output()?;
        output.assert_was_killed()?;
        output.assert_failure()?;
        Ok(())
    })
    .await?
}
