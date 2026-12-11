//! Configured Testnet NU8 activation, block relay, persistence, and competing-branch acceptance.
//! All peers and RPC listeners are loopback-only; the fixture has a distinct network magic.

use std::{net::SocketAddr, path::Path, sync::Arc, time::Duration};

use color_eyre::eyre::{eyre, Context, Result};
use tempfile::TempDir;
use zebra_chain::{
    block::{self, Block, Height},
    parameters::{Network, NetworkUpgrade},
    serialization::{ZcashDeserializeInto as _, ZcashSerialize as _},
};
use zebra_node_services::rpc_client::RpcRequestClient;
use zebra_rpc::{client::BlockProposalResponse, server::OPENED_RPC_ENDPOINT_MSG};
use zebra_test::{args, command::TestChild};
use zebrad::config::ZebradConfig;

use crate::common::{
    config::{read_listen_addr_from_logs, testdir},
    launch::{kill_and_assert_stopped, wait_for_mempool_activation, ZebradTestDirExt},
    regtest::MiningRpcMethods,
};

const NU8: u32 = 10;
const SYNC_TIMEOUT: Duration = Duration::from_secs(120);

struct Node {
    child: TestChild<TempDir>,
    p2p: SocketAddr,
    rpc: RpcRequestClient,
}

impl Node {
    async fn start(
        config: &ZebradConfig,
        state_dir: &Path,
        peer: Option<SocketAddr>,
    ) -> Result<Self> {
        let mut config = config.clone();
        config.network.initial_testnet_peers = peer.into_iter().map(|p| p.to_string()).collect();
        config.state.cache_dir = state_dir.to_owned();
        config.tracing.filter =
            Some("warn,zebra_network::peer_set::initialize=info,zebra_rpc::server=info".to_owned());

        tokio::task::spawn_blocking(move || {
            let mut child = testdir()?
                .with_exact_config(&config)?
                .spawn_child(args!["start"])?
                .with_timeout(Duration::from_secs(60))?;
            let p2p = read_listen_addr_from_logs(&mut child, "Opened Zcash protocol endpoint at ")?;
            let rpc = RpcRequestClient::new_with_timeout(
                read_listen_addr_from_logs(&mut child, OPENED_RPC_ENDPOINT_MSG)?,
                Duration::from_secs(15),
            );
            Ok(Self { child, p2p, rpc })
        })
        .await?
    }

    fn stop(self) -> Result<()> {
        kill_and_assert_stopped(self.child)
    }

    async fn block_at(&self, height: u32) -> Result<Arc<Block>> {
        self.rpc
            .get_block(i32::try_from(height)?)
            .await
            .map_err(|err| eyre!(err))?
            .ok_or_else(|| eyre!("missing block at height {height}"))
    }

    async fn wait_for_tip(&self, height: u32, hash: block::Hash) -> Result<()> {
        let mut observed = None;
        tokio::time::timeout(SYNC_TIMEOUT, async {
            loop {
                let info = self.rpc.blockchain_info().await?;
                observed = Some((info.blocks(), info.best_block_hash()));
                // An empty Testnet node can report the configured genesis as its tip.
                if observed == Some((Height(height), hash))
                    && self
                        .block_at(height)
                        .await
                        .is_ok_and(|block| block.hash() == hash)
                {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        })
        .await
        .wrap_err_with(|| {
            format!(
                "node {} did not reach {height}/{hash}: {observed:?}",
                self.p2p
            )
        })?
    }

    async fn propose_and_submit(&self, network: &Network, height: u32) -> Result<block::Hash> {
        let (mut block, template_height) = self.rpc.block_from_template(network).await?;
        assert_eq!(template_height, Height(height));
        assert_eq!(block.coinbase_height(), Some(Height(height)));
        if height >= NU8 {
            assert_eq!(block.transactions[0].version(), 7);
        } else {
            assert!(block.transactions[0].version() < 7);
        }
        // Ensure independently mined branches diverge even with the same timestamp.
        Arc::make_mut(&mut block.header).nonce = [1; 32].into();
        let raw = hex::encode(block.zcash_serialize_to_vec()?);
        let proposal: BlockProposalResponse = self
            .rpc
            .json_result_from_call(
                "getblocktemplate",
                format!(r#"[{{"mode":"proposal","data":"{raw}"}}]"#),
            )
            .await
            .map_err(|err| eyre!(err))?;
        assert_eq!(proposal, BlockProposalResponse::Valid);
        let hash = block.hash();
        self.rpc.submit_block(block).await?;
        self.wait_for_tip(height, hash).await?;
        Ok(hash)
    }
}

/// Two nodes activate NU8 on an isolated configured Testnet, then reconcile divergent blocks.
/// A third, empty node must download and verify the winning chain through activation.
#[tokio::test(flavor = "multi_thread")]
async fn configured_testnet_nu8_relay_reorg_and_restart() -> Result<()> {
    let _init_guard = zebra_test::init();
    tokio::time::timeout(Duration::from_secs(480), async {
        let config: ZebradConfig = toml::from_str(include_str!("../nu8-testnet.toml"))?;
        let network = &config.network.network;
        assert!(!network.is_regtest() && !network.is_default_testnet());
        assert!(network.disable_pow());
        assert_eq!(
            NetworkUpgrade::Nu8.activation_height(network),
            Some(Height(NU8))
        );
        assert_eq!(network.checkpoint_list().max_height(), Height(0));
        let genesis = zebra_test::vectors::BLOCK_TESTNET_GENESIS_BYTES
            .as_slice()
            .zcash_deserialize_into::<Block>()?;
        assert_eq!(genesis.hash(), network.genesis_hash());

        let a_state = testdir()?;
        let b_state = testdir()?;
        let a = Node::start(&config, a_state.path(), None).await?;
        let b = Node::start(&config, b_state.path(), Some(a.p2p)).await?;
        // Only A receives genesis by RPC. B must fetch it over P2P.
        a.rpc.submit_block(genesis).await?;
        wait_for_mempool_activation(&a.rpc).await?;
        b.wait_for_tip(0, network.genesis_hash()).await?;
        wait_for_mempool_activation(&b.rpc).await?;

        a.rpc.generate(NU8 - 2).await?;
        let shared = a.propose_and_submit(network, NU8 - 1).await?;
        b.wait_for_tip(NU8 - 1, shared).await?;

        // Disconnect B before activation and build two branches from the same parent.
        b.stop()?;
        let b = Node::start(&config, b_state.path(), None).await?;
        b.wait_for_tip(NU8 - 1, shared).await?;
        let b_activation = b.rpc.generate(1).await?[0];
        let b_tip = b.propose_and_submit(network, NU8 + 1).await?;

        let a_activation = a.propose_and_submit(network, NU8).await?;
        assert_ne!(a_activation, b_activation);
        let a_tip = a.rpc.generate(2).await?[1];
        a.wait_for_tip(NU8 + 2, a_tip).await?;
        b.wait_for_tip(NU8 + 1, b_tip).await?;

        // Restore A's winning branch from disk, reconnect, and observe B switch branches.
        a.stop()?;
        let a = Node::start(&config, a_state.path(), Some(b.p2p)).await?;
        a.wait_for_tip(NU8 + 2, a_tip).await?;
        b.wait_for_tip(NU8 + 2, a_tip).await?;
        assert_eq!(b.block_at(NU8).await?.hash(), a_activation);
        let final_tip = a.propose_and_submit(network, NU8 + 3).await?;
        b.wait_for_tip(NU8 + 3, final_tip).await?;

        // Rewind past the activation boundary and restore it on the same node.
        let params = serde_json::to_string(&[shared.to_string()])?;
        a.rpc
            .json_result_from_call::<()>("invalidateblock", &params)
            .await
            .map_err(|err| eyre!(err))?;
        let pre_activation = a.block_at(NU8 - 2).await?.hash();
        a.wait_for_tip(NU8 - 2, pre_activation).await?;
        let (candidate, height) = a.rpc.block_from_template(network).await?;
        assert_eq!(height, Height(NU8 - 1));
        assert!(candidate.transactions[0].version() < 7);
        let _: Vec<block::Hash> = a
            .rpc
            .json_result_from_call("reconsiderblock", &params)
            .await
            .map_err(|err| eyre!(err))?;
        a.wait_for_tip(NU8 + 3, final_tip).await?;

        b.stop()?;
        let observer_state = testdir()?;
        let observer = Node::start(&config, observer_state.path(), Some(a.p2p)).await?;
        observer.wait_for_tip(NU8 + 3, final_tip).await?;
        assert_eq!(observer.block_at(NU8).await?.hash(), a_activation);
        observer.stop()?;
        a.stop()
    })
    .await
    .wrap_err("configured Testnet NU8 acceptance timed out")?
}
