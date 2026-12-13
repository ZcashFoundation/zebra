//! Tests that start from the `tip` disk.

use std::net::SocketAddr;

use color_eyre::eyre::{Result, WrapErr};
use serde_json::Value;
use tempfile::TempDir;
use zebra_chain::parameters::Network::Mainnet;
use zebra_node_services::rpc_client::RpcRequestClient;
use zebra_rpc::server::OPENED_RPC_ENDPOINT_MSG;
use zebra_state::state_database_format_version_in_code;
use zebra_test::{command::TestChild, prelude::*};

use crate::common::{
    cached_state::{wait_for_state_version_message, wait_for_state_version_upgrade},
    config::{parse_listen_addr, read_listen_addr_from_logs},
    launch::spawn_zebrad_for_rpc,
    lightwalletd::lwd_integration_test,
    sync::SYNC_FINISHED_REGEX,
    test_type::TestType::{self, UpdateZebraCachedStateNoRpc},
};

/// Make sure `zebrad` can sync from peers to the tip, but don't launch `lightwalletd`.
#[test]
#[ignore = "needs a chain disk"]
fn sync_update() -> Result<()> {
    lwd_integration_test(UpdateZebraCachedStateNoRpc)
}

/// Test `zebra-checkpoints` against a synced chain.
///
/// See [`crate::common::checkpoints`] for more information.
#[cfg(feature = "zebra-checkpoints")]
#[tokio::test]
#[ignore = "needs a chain disk"]
async fn generate_checkpoints() -> Result<()> {
    crate::common::checkpoints::run(Mainnet).await
}

/// Make a synced `getblock` RPC call against cached Zebra state.
#[tokio::test]
#[ignore = "needs a chain disk"]
async fn rpc_get_block_from_cached_state() -> Result<()> {
    let _init_guard = zebra_test::init();

    let test_type = TestType::UpdateZebraCachedStateWithRpc;
    let network = Mainnet;

    let mut zebrad =
        spawn_zebrad_for_rpc(network, "rpc_get_block_from_cached_state", test_type, false)?;

    let zebra_rpc_address = read_listen_addr_from_logs(&mut zebrad, OPENED_RPC_ENDPOINT_MSG)?;

    let client = RpcRequestClient::new(zebra_rpc_address);

    // Make a getblock test that works only on synced node (high block number).
    // The block is before the mandatory checkpoint, so the checkpoint cached state can be used
    // if desired.
    let res = client
        .text_from_call("getblock", r#"["1180900", 0]"#.to_string())
        .await?;

    // Simple textual check to avoid fully parsing the response, for simplicity
    let expected_bytes = zebra_test::vectors::MAINNET_BLOCKS
        .get(&1_180_900)
        .expect("test block must exist");
    let expected_hex = hex::encode(expected_bytes);
    assert!(
        res.contains(&expected_hex),
        "response did not contain the desired block: {res}"
    );

    Ok(())
}

/// `z_getsubtreesbyindex` calls to snapshot: the pool, the start index, and the limit.
const SUBTREE_SNAPSHOT_CALLS: [(&str, u16, u16); 7] = [
    ("sapling", 0, 1),
    ("sapling", 0, 11),
    ("sapling", 17, 1),
    ("sapling", 1090, 6),
    ("orchard", 0, 1),
    ("orchard", 338, 1),
    ("orchard", 585, 1),
];

/// Snapshot the `z_getsubtreesbyindex` method in a synchronized chain.
#[tokio::test]
#[ignore = "needs a chain disk"]
async fn fully_synced_rpc_z_getsubtreesbyindex_snapshot_test() -> Result<()> {
    let _init_guard = zebra_test::init();

    // We're only using cached Zebra state here, so this test type is the most similar
    let test_type = TestType::UpdateZebraCachedStateWithRpc;

    let mut zebrad = spawn_zebrad_for_rpc(
        Mainnet,
        "rpc_z_getsubtreesbyindex_sync_snapshots",
        test_type,
        true,
    )?;

    let zebra_rpc_address = wait_for_synced_rpc(&mut zebrad)?;
    let client = RpcRequestClient::new(zebra_rpc_address);

    for (pool, start_index, limit) in SUBTREE_SNAPSHOT_CALLS {
        let res = client
            .call(
                "z_getsubtreesbyindex",
                format!(r#"["{pool}", {start_index}, {limit}]"#),
            )
            .await?;
        let body = res
            .bytes()
            .await
            .wrap_err("failed to read z_getsubtreesbyindex response body")?;
        let parsed: Value =
            serde_json::from_slice(&body).wrap_err("invalid z_getsubtreesbyindex JSON response")?;
        // The client gives every request a distinct id, so it changes between runs.
        insta::assert_json_snapshot!(
            format!("z_getsubtreesbyindex_mainnet_{pool}_{start_index}_{limit}"),
            parsed,
            { ".id" => "[id]" }
        );
    }

    zebrad.kill(false)?;

    let output = zebrad.wait_with_output()?;
    let output = output.assert_failure()?;

    // [Note on port conflict](#Note on port conflict)
    output
        .assert_was_killed()
        .wrap_err("Possible port conflict. Are there other zebrad tests running?")?;

    Ok(())
}

/// Waits for `zebrad` to upgrade its state, open its RPC endpoint, and load the cached chain.
///
/// Returns the RPC endpoint address.
fn wait_for_synced_rpc(zebrad: &mut TestChild<TempDir>) -> Result<SocketAddr> {
    // Store the state version message so we can wait for the upgrade later if needed.
    let state_version_message = wait_for_state_version_message(zebrad)?;

    // It doesn't matter how long the state version upgrade takes,
    // because the sync finished regex is repeated every minute.
    let startup_logs = wait_for_state_version_upgrade(
        zebrad,
        &state_version_message,
        state_database_format_version_in_code(),
        [OPENED_RPC_ENDPOINT_MSG.to_string()],
    )?;
    let rpc_log = startup_logs
        .iter()
        .find(|line| line.contains(OPENED_RPC_ENDPOINT_MSG))
        .expect("the RPC endpoint log was matched");
    let zebra_rpc_address = parse_listen_addr(rpc_log, OPENED_RPC_ENDPOINT_MSG)?;

    // Wait for zebrad to load the full cached blockchain.
    zebrad.expect_stdout_line_matches(SYNC_FINISHED_REGEX)?;

    Ok(zebra_rpc_address)
}

/// Check that the indexer has a spending transaction ID for every spend in the last 500 blocks.
#[cfg(feature = "indexer")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a chain disk"]
async fn has_spending_transaction_ids() -> Result<()> {
    use zebra_chain::chain_tip::ChainTip;

    use crate::common::{
        cached_state::{future_blocks, start_state_service_with_cache_dir},
        test_type::TestType::UpdateZebraCachedStateWithRpc,
    };

    let _init_guard = zebra_test::init();
    let test_name = "has_spending_transaction_ids_test";
    let network = Mainnet;

    let zebrad_state_path = TestType::zebrad_state_path(test_name, &network)?;

    tracing::info!("loading blocks for non-finalized state");

    let non_finalized_blocks =
        future_blocks(&network, UpdateZebraCachedStateWithRpc, test_name, 100).await?;

    let (mut state, mut read_state, latest_chain_tip, _chain_tip_change) =
        start_state_service_with_cache_dir(&network, zebrad_state_path).await?;

    tracing::info!("committing blocks to non-finalized state");

    spending_ids::commit_blocks(&mut state, non_finalized_blocks).await?;

    let mut tip_hash = latest_chain_tip
        .best_tip_hash()
        .expect("cached state must not be empty");

    tracing::info!("checking indexes of spending transaction ids");

    // Read the last 500 blocks, which is greater than the 100 non-finalized blocks
    // retained by the test cache, so both finalized and non-finalized state are checked.
    let num_blocks_to_check = 500;
    let mut is_failure = false;
    for depth in 0..num_blocks_to_check {
        let block = spending_ids::read_block(&mut read_state, tip_hash).await?;

        is_failure |= !spending_ids::block_has_spending_ids(&mut read_state, &block, depth).await?;

        if depth % 25 == 0 {
            tracing::info!(
                height = ?block.coinbase_height(),
                "has all spending tx ids at and above block"
            );
        }

        tip_hash = block.header.previous_block_hash;
    }

    assert!(
        !is_failure,
        "at least one spend was missing a spending transaction id"
    );

    Ok(())
}

/// Helpers for [`has_spending_transaction_ids`].
#[cfg(feature = "indexer")]
mod spending_ids {
    use std::sync::Arc;

    use color_eyre::eyre::{eyre, Result};
    use tower::{Service, ServiceExt};

    use zebra_chain::{
        block::{self, Block},
        transparent::Input,
    };
    use zebra_state::{
        CommitSemanticallyVerifiedBlockRequest, MappedRequest, ReadRequest, ReadResponse,
        ReadStateService, SemanticallyVerifiedBlock, Spend,
    };

    use crate::common::cached_state::BoxStateService;

    /// Commits `blocks` to the non-finalized state, checking each returned hash.
    pub async fn commit_blocks(state: &mut BoxStateService, blocks: Vec<Block>) -> Result<()> {
        for block in blocks {
            let expected_hash = block.hash();
            let block = SemanticallyVerifiedBlock::with_hash(Arc::new(block), expected_hash);
            let block_hash = CommitSemanticallyVerifiedBlockRequest(block)
                .mapped_oneshot(state)
                .await
                .map_err(|err| eyre!(err))?;

            assert_eq!(
                expected_hash, block_hash,
                "state should respond with expected block hash"
            );
        }

        Ok(())
    }

    /// Reads the block with `hash`, which must be in the state.
    pub async fn read_block(
        read_state: &mut ReadStateService,
        hash: block::Hash,
    ) -> Result<Arc<Block>> {
        let ReadResponse::Block(block) = read_state
            .ready()
            .await
            .map_err(|err| eyre!(err))?
            .call(ReadRequest::Block(hash.into()))
            .await
            .map_err(|err| eyre!(err))?
        else {
            panic!("unexpected response to Block request");
        };

        Ok(block.expect("should have block with latest_chain_tip hash"))
    }

    /// Checks the indexed spending transaction ID of every spend in `block`.
    ///
    /// Returns `false` if any spend has no indexed transaction ID.
    pub async fn block_has_spending_ids(
        read_state: &mut ReadStateService,
        block: &Block,
        depth: usize,
    ) -> Result<bool> {
        let spends_with_spending_tx_hashes = block.transactions.iter().flat_map(|tx| {
            let tx_hash = tx.hash();
            tx.inputs()
                .iter()
                .filter_map(Input::outpoint)
                .map(Spend::from)
                .chain(tx.sprout_nullifiers().map(Spend::from))
                .chain(tx.sapling_nullifiers().map(Spend::from))
                .chain(tx.orchard_nullifiers().map(Spend::from))
                .map(|spend| (spend, tx_hash))
                .collect::<Vec<_>>()
        });

        let mut has_all = true;
        for (spend, expected_transaction_hash) in spends_with_spending_tx_hashes {
            let ReadResponse::TransactionId(transaction_hash) = read_state
                .ready()
                .await
                .map_err(|err| eyre!(err))?
                .call(ReadRequest::SpendingTransactionId(spend))
                .await
                .map_err(|err| eyre!(err))?
            else {
                panic!("unexpected response to SpendingTransactionId request");
            };

            let Some(transaction_hash) = transaction_hash else {
                tracing::warn!(
                    ?spend,
                    depth,
                    height = ?block.coinbase_height(),
                    "querying spending tx id for spend failed"
                );
                has_all = false;
                continue;
            };

            assert_eq!(
                transaction_hash, expected_transaction_hash,
                "spending transaction hash should match expected transaction hash"
            );
        }

        Ok(has_all)
    }
}
