//! Test submitblock RPC method on Regtest.
//!
//! This test will get block templates via the `getblocktemplate` RPC method and submit them as new blocks
//! via the `submitblock` RPC method on Regtest.

use std::sync::Arc;

use color_eyre::eyre::{eyre, Context, Result};
use tempfile::TempDir;
use tower::BoxError;

use zebra_chain::{
    block::{self, Block, Height},
    parameters::{testnet::ConfiguredActivationHeights, Network},
    primitives::byte_array::increment_big_endian,
    serialization::{ZcashDeserializeInto, ZcashSerialize},
};
use zebra_node_services::rpc_client::RpcRequestClient;
use zebra_rpc::{
    client::{
        BlockTemplateResponse, BlockTemplateTimeSource, GetBlockchainInfoResponse, HexData,
        SubmitBlockResponse,
    },
    methods::GetBlockHash,
    proposal_block_from_template,
    server::{self, OPENED_RPC_ENDPOINT_MSG},
};
use zebra_test::{args, command::TestChild};

use crate::common::{
    config::{os_assigned_rpc_port_config, read_listen_addr_from_logs, testdir},
    launch::{kill_and_assert_stopped, wait_for_mempool_activation, ZebradTestDirExt},
};

/// Number of blocks that should be submitted before the test is considered successful.
const NUM_BLOCKS_TO_SUBMIT: usize = 200;

pub(crate) async fn submit_blocks_test() -> Result<()> {
    let _init_guard = zebra_test::init();

    let net = Network::new_regtest(
        ConfiguredActivationHeights {
            nu5: Some(100),
            ..Default::default()
        }
        .into(),
    );
    let mut config = os_assigned_rpc_port_config(false, &net)?;
    config.mempool.debug_enable_at_height = Some(0);

    let mut zebrad = testdir()?
        .with_config(&mut config)?
        .spawn_child(args!["start"])?;

    let rpc_address = read_listen_addr_from_logs(&mut zebrad, OPENED_RPC_ENDPOINT_MSG)?;

    let client = RpcRequestClient::new(rpc_address);
    wait_for_mempool_activation(&client).await?;

    for _ in 1..=NUM_BLOCKS_TO_SUBMIT {
        let (mut block, height) = client.block_from_template(&net).await?;

        while !net.disable_pow()
            && zebra_consensus::difficulty_is_valid(&block.header, &net, &height, &block.hash())
                .is_err()
        {
            increment_big_endian(Arc::make_mut(&mut block.header).nonce.as_mut());
        }

        client.submit_block(block).await?;
    }

    zebrad.kill(false)?;

    let output = zebrad.wait_with_output()?;
    let output = output.assert_failure()?;

    output
        .assert_was_killed()
        .wrap_err("Possible port conflict. Are there other zebrad tests running?")
}

/// A child `zebrad` that mines a chain on a network without proof of work, for tests that need
/// its blocks.
pub struct Miner {
    zebrad: TestChild<TempDir>,
    client: RpcRequestClient,
}

impl Miner {
    /// Starts a miner with only the genesis block of `network`.
    pub async fn start(network: &Network) -> Result<Self> {
        let mut config = os_assigned_rpc_port_config(false, network)?;
        config.mempool.debug_enable_at_height = Some(0);

        let mut zebrad = testdir()?
            .with_config(&mut config)?
            .spawn_child(args!["start"])?;
        let rpc_address = read_listen_addr_from_logs(&mut zebrad, OPENED_RPC_ENDPOINT_MSG)?;
        let client = RpcRequestClient::new(rpc_address);

        // On Regtest, `zebrad` commits the genesis block itself.
        if !network.is_regtest() {
            let genesis = network
                .block_parsed_iter()
                .next()
                .ok_or_else(|| eyre!("no genesis block for {network}"))?;
            client.submit_block(genesis).await?;
        }
        wait_for_mempool_activation(&client).await?;

        Ok(Self { zebrad, client })
    }

    /// Mines `num_blocks` blocks on the best chain, and returns the whole chain from the genesis
    /// block.
    pub async fn mine(&self, num_blocks: u32) -> Result<Vec<Arc<Block>>> {
        self.client.generate(num_blocks).await?;

        let tip = self.client.blockchain_info().await?.blocks();
        let mut chain = Vec::new();
        for height in 0..=tip.0 {
            let block = self
                .client
                .get_block(height.try_into()?)
                .await
                .map_err(|err| eyre!(err))?
                .ok_or_else(|| eyre!("no block at height {height} below the tip"))?;
            chain.push(block);
        }

        Ok(chain)
    }

    /// Removes the blocks above `height` from the best chain, so the next mined block is a
    /// different one at the height after it.
    pub async fn rewind(&self, height: u32) -> Result<()> {
        let hash: GetBlockHash = self
            .client
            .json_result_from_call("getblockhash", format!("[{}]", height + 1))
            .await
            .map_err(|err| eyre!(err))?;

        self.client
            .json_result_from_call("invalidateblock", format!(r#"["{}"]"#, hash.hash()))
            .await
            .map_err(|err| eyre!(err))
    }

    /// Stops the miner.
    pub fn stop(self) -> Result<()> {
        kill_and_assert_stopped(self.zebrad)
    }
}

#[allow(dead_code)]
pub trait MiningRpcMethods {
    async fn block_from_template(&self, net: &Network) -> Result<(Block, Height)>;
    async fn submit_block(&self, block: Block) -> Result<()>;
    async fn get_block(&self, height: i32) -> Result<Option<Arc<Block>>, BoxError>;
    async fn generate(&self, num_blocks: u32) -> Result<Vec<block::Hash>>;
    async fn blockchain_info(&self) -> Result<GetBlockchainInfoResponse>;
}

impl MiningRpcMethods for RpcRequestClient {
    async fn block_from_template(&self, net: &Network) -> Result<(Block, Height)> {
        let block_template: BlockTemplateResponse = self
            .json_result_from_call("getblocktemplate", "[]".to_string())
            .await
            .expect("response should be success output with a serialized `GetBlockTemplate`");

        Ok((
            proposal_block_from_template(&block_template, BlockTemplateTimeSource::default(), net)?,
            Height(block_template.height()),
        ))
    }

    async fn submit_block(&self, block: Block) -> Result<()> {
        let block_data = hex::encode(block.zcash_serialize_to_vec()?);

        let submit_block_response: SubmitBlockResponse = self
            .json_result_from_call("submitblock", format!(r#"["{block_data}"]"#))
            .await
            .map_err(|err| eyre!(err))?;

        match submit_block_response {
            SubmitBlockResponse::Accepted => Ok(()),
            SubmitBlockResponse::ErrorResponse(err) => {
                Err(eyre!("block submission failed: {err:?}"))
            }
        }
    }

    async fn get_block(&self, height: i32) -> Result<Option<Arc<Block>>, BoxError> {
        match self
            .json_result_from_call("getblock", format!(r#"["{height}", 0]"#))
            .await
        {
            Ok(HexData(raw_block)) => {
                let block = raw_block.zcash_deserialize_into::<Block>()?;
                Ok(Some(Arc::new(block)))
            }
            Err(err)
                if err
                    .downcast_ref::<jsonrpsee_types::ErrorObject>()
                    .is_some_and(|err| {
                        let error: i32 = server::error::LegacyCode::InvalidParameter.into();
                        err.code() == error
                    }) =>
            {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    async fn generate(&self, num_blocks: u32) -> Result<Vec<block::Hash>> {
        self.json_result_from_call("generate", format!("[{num_blocks}]"))
            .await
            .map(|response: Vec<GetBlockHash>| response.into_iter().map(|rsp| rsp.hash()).collect())
            .map_err(|err| eyre!(err))
    }

    async fn blockchain_info(&self) -> Result<GetBlockchainInfoResponse> {
        self.json_result_from_call("getblockchaininfo", "[]")
            .await
            .map_err(|err| eyre!(err))
    }
}
