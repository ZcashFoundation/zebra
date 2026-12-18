//! Runs a block syncer in the test process, and records what it does.
//!
//! # Warning
//!
//! Test functions in this file will not be run.
//! This file is only for test library code.

use std::{
    collections::HashMap,
    iter,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};

use color_eyre::eyre::{eyre, Report, Result, WrapErr};
use tempfile::TempDir;
use tokio::{runtime::Runtime, sync::mpsc};
use tower::{buffer::Buffer, service_fn, util::BoxCloneService, BoxError, ServiceExt};

use zebra_chain::{
    block::{self, genesis::regtest_genesis_block, Height},
    chain_sync_status::ChainSyncStatus,
    chain_tip::ChainTip,
    parameters::{Network, ShieldedPoolFreezes},
    transparent,
};
use zebra_network::CacheDir;
use zebra_state::{LatestChainTip, ReadStateService};
use zebrad::{
    components::{
        block_sync::{net::PeerSetNet, BlockSync},
        sync::{SyncStatus, VERIFICATION_PIPELINE_SCALING_MULTIPLIER},
        ChainSync,
    },
    config::ZebradConfig,
};

use super::{config::persistent_test_config, sync::ChainPeer};

/// The longest that a [`SyncNode`] can take to reach the state that a test waits for.
///
/// This covers a few of the syncer's restart delays, which take 67 seconds each outside Regtest.
const SYNC_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The number of misbehavior reports that can wait to be recorded.
const MISBEHAVIOR_BUFFER: usize = 1_000;

/// The number of requests that can wait for the state service of a [`SyncNode`].
const STATE_BUFFER_BOUND: usize = 100;

/// The syncer that a [`SyncNode`] runs.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Syncer {
    /// [`ChainSync`], which follows the block hashes that peers send.
    ChainSync,
    /// [`BlockSync`], which verifies the block headers first, and downloads the blocks of verified
    /// headers.
    HeadersFirst,
}

/// Something that a [`SyncNode`] did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Action {
    /// The syncer sent a request to its peers that is not for headers or blocks.
    AskPeers,
    /// The syncer asked its peers for headers.
    AskHeaders,
    /// The syncer asked its peers for the blocks with these hashes.
    AskBlocks(Vec<block::Hash>),
    /// The syncer asked the state to cut the header chain at the header with this hash.
    RejectHeader(block::Hash),
    /// The block verifier answered the block with this hash with an error that a test chose.
    InjectedError(block::Hash),
    /// The syncer reported a peer for misbehavior.
    Misbehavior {
        /// The peer.
        addr: zebra_network::PeerSocketAddr,
        /// The score added for it.
        score: u32,
    },
    /// The syncer handed the block at this height to the block verifier.
    Verify(Height),
    /// The block verifier handed the verified block at this height to the state.
    Commit(Height),
    /// The state answered that it committed this block.
    Committed(block::Hash),
}

/// An answer of the block verifier that a test chooses for one block.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum VerifierFault {
    /// The block spends a transparent output twice, every time it is verified.
    DoubleSpend,
    /// The block spends a transparent output twice, the first time it is verified. After that it
    /// is verified as it is.
    DoubleSpendOnce,
    /// The state is unavailable the first time the block is verified, which says nothing about
    /// the block. After that it is verified as it is.
    StateErrorOnce,
}

impl VerifierFault {
    /// Whether the verifier answers with an error, after `earlier` answers for the same block.
    fn answers_with_error(self, earlier: u32) -> bool {
        match self {
            VerifierFault::DoubleSpend => true,
            VerifierFault::DoubleSpendOnce | VerifierFault::StateErrorOnce => earlier == 0,
        }
    }

    /// The error that the verifier answers for `block`.
    fn error(self, block: &block::Block) -> BoxError {
        let source = match self {
            VerifierFault::DoubleSpend | VerifierFault::DoubleSpendOnce => {
                let outpoint = transparent::OutPoint {
                    hash: block.transactions[0].hash(),
                    index: 0,
                };
                zebra_consensus::VerifyBlockError::Transaction(
                    zebra_consensus::error::TransactionError::DuplicateTransparentSpend(outpoint),
                )
            }
            VerifierFault::StateErrorOnce => zebra_consensus::VerifyBlockError::StateService {
                source: "the state service is not available".into(),
                hash: block.hash(),
            },
        };
        zebra_consensus::RouterError::Block {
            source: Box::new(source),
        }
        .into()
    }
}

/// An [`Action`], and the node's status just before it.
#[derive(Clone, Debug)]
pub struct Step {
    /// What the node did.
    pub action: Action,
    /// The height of the node's best tip.
    pub tip: Option<Height>,
    /// Whether the syncer reported that the node is close to the tip of the network's chain.
    pub close_to_tip: bool,
    /// When the node did it.
    pub at: Instant,
}

/// Records the steps of a [`SyncNode`].
#[derive(Clone)]
struct Recorder {
    steps: mpsc::UnboundedSender<Step>,
    chain_tip: LatestChainTip,
    /// The status of the syncer. Set before the syncer starts.
    sync_status: Arc<OnceLock<SyncStatus>>,
}

impl Recorder {
    fn record(&self, action: Action) {
        // The receiver is only closed when the test has finished with the node.
        let _ = self.steps.send(Step {
            action,
            tip: self.chain_tip.best_tip_height(),
            close_to_tip: self
                .sync_status
                .get()
                .is_some_and(|status| status.is_close_to_tip()),
            at: Instant::now(),
        });
    }
}

/// A node that runs the state, the block verifier, the network and a block syncer in the test
/// process, like `zebrad start`, without the parts that a syncer doesn't need.
///
/// The node doesn't answer its peers, or download the blocks that they announce. So every block
/// in its state came through its syncer.
pub struct SyncNode {
    steps: mpsc::UnboundedReceiver<Step>,
    /// The node's block verifier, for blocks that come from elsewhere than the syncer.
    verifier: BoxCloneService<zebra_consensus::Request, block::Hash, BoxError>,
    /// The node's state service, for requests of its operator.
    state: BoxCloneService<zebra_state::Request, zebra_state::Response, BoxError>,
    /// The steps that a test has already waited for.
    seen: Vec<Step>,
    chain_tip: LatestChainTip,
    read_state: ReadStateService,
    sync_status: SyncStatus,

    /// Runs the node's tasks.
    ///
    /// Declared last, so it is dropped after the state handles.
    runtime: Runtime,
}

impl SyncNode {
    /// Returns a config for a node on `network` that keeps its state in `dir`, and that only
    /// knows `peer`.
    pub fn config(network: &Network, dir: &TempDir, peer: &ChainPeer) -> Result<ZebradConfig> {
        Self::config_with_peers(network, dir, &[peer])
    }

    /// Returns a config for a node on `network` that keeps its state in `dir`, and that only
    /// knows `peers`.
    pub fn config_with_peers(
        network: &Network,
        dir: &TempDir,
        peers: &[&ChainPeer],
    ) -> Result<ZebradConfig> {
        let mut config = persistent_test_config(network)?;

        config.state.cache_dir = dir.path().to_path_buf();
        // Write each non-finalized block to the backup before it becomes the tip, so a node that
        // restarts has every block that it had when it stopped.
        config.state.debug_skip_non_finalized_state_backup_task = true;

        config.network.cache_dir = CacheDir::disabled();
        config.network.initial_testnet_peers =
            peers.iter().flat_map(|peer| peer.initial_peers()).collect();
        config.network.initial_mainnet_peers = config.network.initial_testnet_peers.clone();
        // On Regtest every peer listens on 127.0.0.1, so the node connects to each of them there.
        config.network.max_connections_per_ip = peers.len().max(1);

        Ok(config)
    }

    /// Starts a node with `config` that runs `syncer`.
    pub fn start(config: &ZebradConfig, syncer: Syncer) -> Result<Self> {
        Self::start_with_verifier_faults(config, syncer, [])
    }

    /// Starts a node with `config` that runs `syncer`, whose block verifier answers the blocks
    /// with the hashes in `verifier_faults` as each fault says. Only the headers-first syncer gets
    /// that verifier.
    pub fn start_with_verifier_faults(
        config: &ZebradConfig,
        syncer: Syncer,
        verifier_faults: impl IntoIterator<Item = (block::Hash, VerifierFault)>,
    ) -> Result<Self> {
        let verifier_faults: Vec<_> = verifier_faults.into_iter().collect();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()?;

        let (steps_tx, steps) = mpsc::unbounded_channel();
        let network = &config.network.network;

        let (chain_tip, read_state, sync_status, verifier, state) = runtime.block_on(async {
            let (_, max_checkpoint_height) =
                zebra_consensus::router::init_checkpoint_list(config.consensus.clone(), network);
            let (state, read_state, chain_tip, _chain_tip_change) = zebra_state::init(
                config.state.clone(),
                network,
                max_checkpoint_height,
                ShieldedPoolFreezes::builtin(network),
                config.sync.checkpoint_verify_concurrency_limit
                    * (VERIFICATION_PIPELINE_SCALING_MULTIPLIER + 1),
            )
            .await;
            let state = Buffer::new(state, STATE_BUFFER_BOUND);

            let recorder = Recorder {
                steps: steps_tx,
                chain_tip: chain_tip.clone(),
                sync_status: Arc::default(),
            };

            let (peer_set, _address_book, misbehavior_tx, _advertiser) = zebra_network::init(
                config.network.clone(),
                service_fn(|_request: zebra_network::Request| async {
                    Ok::<_, BoxError>(zebra_network::Response::Nil)
                }),
                chain_tip.clone(),
                "Sync test node".to_string(),
            )
            .await;
            let peer_set = {
                let recorder = recorder.clone();
                peer_set.map_request(move |request: zebra_network::Request| {
                    recorder.record(match &request {
                        zebra_network::Request::FindHeaders { .. } => Action::AskHeaders,
                        zebra_network::Request::BlocksByHash(hashes) => {
                            Action::AskBlocks(hashes.iter().copied().collect())
                        }
                        zebra_network::Request::BlockDownload { hash, .. } => {
                            Action::AskBlocks(vec![*hash])
                        }
                        _ => Action::AskPeers,
                    });
                    request
                })
            };

            let recorded_state = {
                let commits = recorder.clone();
                let committed = recorder.clone();
                state
                    .clone()
                    .map_request(move |request| {
                        match &request {
                            zebra_state::Request::CommitCheckpointVerifiedBlock(block) => {
                                commits.record(Action::Commit(block.height))
                            }
                            zebra_state::Request::CommitSemanticallyVerifiedBlock(block) => {
                                commits.record(Action::Commit(block.height))
                            }
                            zebra_state::Request::RejectHeader(hash) => {
                                commits.record(Action::RejectHeader(*hash))
                            }
                            _ => {}
                        }
                        request
                    })
                    .map_response(move |response| {
                        if let zebra_state::Response::Committed(hash) = &response {
                            committed.record(Action::Committed(*hash));
                        }
                        response
                    })
            };

            let shared_state = BoxCloneService::new(recorded_state.clone());

            let (verifier, _tx_verifier, _task_handles, max_checkpoint_height) =
                zebra_consensus::router::init_test(
                    config.consensus.clone(),
                    network,
                    recorded_state,
                )
                .await;
            let verifier = {
                let recorder = recorder.clone();
                verifier.map_request(move |request: zebra_consensus::Request| {
                    // A block without a height can't be a block of the peer's chain.
                    if let Some(height) = request.block().coinbase_height() {
                        recorder.record(Action::Verify(height));
                    }
                    request
                })
            };

            // Record the syncer's misbehavior reports on their way to the network.
            let misbehavior_tx = {
                let (recorded_tx, mut recorded_rx) =
                    mpsc::channel::<zebra_network::MisbehaviorReport>(MISBEHAVIOR_BUFFER);
                let recorder = recorder.clone();
                tokio::spawn(async move {
                    while let Some(report) = recorded_rx.recv().await {
                        recorder.record(Action::Misbehavior {
                            addr: report.addr,
                            score: report.score,
                        });
                        if misbehavior_tx.send(report).await.is_err() {
                            break;
                        }
                    }
                });
                recorded_tx
            };

            // Like `zebrad start`, commit the Regtest genesis block before the engine starts.
            // `ChainSync` downloads it, as the tests have always let it do.
            if syncer == Syncer::HeadersFirst
                && network.is_regtest()
                && chain_tip.best_tip_height().is_none()
            {
                verifier
                    .clone()
                    .oneshot(zebra_consensus::Request::Commit(regtest_genesis_block()))
                    .await
                    .expect("the Regtest genesis block is valid");
            }

            let shared_verifier = BoxCloneService::new(verifier.clone());

            // The engine's verifier answers the blocks that the test chose with an error.
            let faulty_verifier = {
                let inner = verifier.clone();
                let recorder = recorder.clone();
                let faults: Arc<HashMap<block::Hash, (VerifierFault, AtomicU32)>> = Arc::new(
                    verifier_faults
                        .into_iter()
                        .map(|(hash, fault)| (hash, (fault, AtomicU32::new(0))))
                        .collect(),
                );
                BoxCloneService::new(service_fn(move |request: zebra_consensus::Request| {
                    let inner = inner.clone();
                    let recorder = recorder.clone();
                    let faults = faults.clone();
                    async move {
                        let block = request.block();
                        let hash = block.hash();
                        if let Some((fault, answered)) = faults.get(&hash) {
                            let earlier = answered.fetch_add(1, Ordering::Relaxed);
                            if fault.answers_with_error(earlier) {
                                recorder.record(Action::InjectedError(hash));
                                return Err(fault.error(&block));
                            }
                        }
                        inner.oneshot(request).await
                    }
                }))
            };

            let sync_status = match syncer {
                Syncer::ChainSync => {
                    let (chain_sync, sync_status) = ChainSync::new(
                        config,
                        max_checkpoint_height,
                        peer_set,
                        verifier,
                        state,
                        read_state.clone(),
                        chain_tip.clone(),
                        misbehavior_tx,
                    );
                    // Nothing has set the status before this, because the syncer hasn't started.
                    let _ = recorder.sync_status.set(sync_status.clone());

                    tokio::spawn(chain_sync.sync());

                    sync_status
                }
                Syncer::HeadersFirst => {
                    let net = PeerSetNet::new(
                        peer_set,
                        misbehavior_tx,
                        config.sync.download_concurrency_limit,
                    );
                    let (block_sync, sync_status) = BlockSync::new(
                        network,
                        max_checkpoint_height,
                        net,
                        faulty_verifier,
                        // Records the header chain cuts that the engine asks for.
                        shared_state.clone(),
                        read_state.clone(),
                        chain_tip.clone(),
                    );
                    // Nothing has set the status before this, because the syncer hasn't started.
                    let _ = recorder.sync_status.set(sync_status.clone());

                    tokio::spawn(block_sync.sync());

                    sync_status
                }
            };

            (
                chain_tip,
                read_state,
                sync_status,
                shared_verifier,
                shared_state,
            )
        });

        Ok(Self {
            steps,
            verifier,
            state,
            seen: Vec::new(),
            chain_tip,
            read_state,
            sync_status,
            runtime,
        })
    }

    /// Waits until the node's best tip is the last block of `chain`, then checks that the node's
    /// best chain is `chain`.
    pub fn wait_for_chain(&mut self, chain: &[Arc<block::Block>]) -> Result<()> {
        let expected: Vec<_> = chain.iter().map(|block| block.hash()).collect();
        let chain_tip = &mut self.chain_tip;

        self.runtime
            .block_on(async {
                tokio::time::timeout(SYNC_TIMEOUT, async {
                    loop {
                        // A change after this can't be missed by the wait below.
                        chain_tip.mark_best_tip_seen();
                        if chain_tip.best_tip_hash().as_ref() == expected.last() {
                            return Ok::<_, Report>(());
                        }
                        chain_tip
                            .best_tip_changed()
                            .await
                            .map_err(|error| eyre!(error))?;
                    }
                })
                .await
            })
            .wrap_err_with(|| {
                format!(
                    "the node did not sync to height {}: its tip is {:?}",
                    chain.len() - 1,
                    self.chain_tip.best_tip_height_and_hash(),
                )
            })??;

        let best_chain = self.best_chain(chain.len())?;
        if best_chain != expected {
            return Err(eyre!(
                "the node's best chain has the expected tip, but not the expected blocks"
            ));
        }

        Ok(())
    }

    /// Returns the hashes of the first `len` blocks of the node's best chain.
    fn best_chain(&self, len: usize) -> Result<Vec<block::Hash>> {
        self.runtime.block_on(async {
            let mut hashes = Vec::with_capacity(len);
            for height in 0..u32::try_from(len)? {
                let response = self
                    .read_state
                    .clone()
                    .oneshot(zebra_state::ReadRequest::BestChainBlockHash(Height(height)))
                    .await
                    .map_err(|error| eyre!(error))?;
                let zebra_state::ReadResponse::BlockHash(Some(hash)) = response else {
                    return Err(eyre!("no block at {height} in the node's best chain"));
                };
                hashes.push(hash);
            }
            Ok(hashes)
        })
    }

    /// Waits until the syncer reports that the node is close to the tip of the network's chain.
    pub fn wait_until_close_to_tip(&mut self) -> Result<()> {
        let sync_status = &mut self.sync_status;

        self.runtime
            .block_on(async {
                tokio::time::timeout(SYNC_TIMEOUT, sync_status.wait_until_close_to_tip()).await
            })
            .wrap_err("the syncer did not report that the node is close to the tip")??;

        Ok(())
    }

    /// Invalidates the block with `hash`, as an operator does with `invalidateblock`.
    pub fn invalidate(&mut self, hash: block::Hash) -> Result<()> {
        let state = self.state.clone();
        self.runtime
            .block_on(state.oneshot(zebra_state::Request::InvalidateBlock(hash)))
            .map_err(|error| eyre!(error))?;

        Ok(())
    }

    /// Hands `block` to the node's block verifier, as a block that came from gossip, and doesn't
    /// wait for the answer.
    pub fn submit_as_gossip(&self, block: Arc<block::Block>) {
        let verifier = self.verifier.clone();
        self.runtime.spawn(async move {
            let _ = verifier
                .oneshot(zebra_consensus::Request::Commit(block))
                .await;
        });
    }

    /// Returns how many of the steps so far are `action`.
    pub fn count(&mut self, action: &Action) -> usize {
        while let Ok(step) = self.steps.try_recv() {
            self.seen.push(step);
        }
        self.seen
            .iter()
            .filter(|step| step.action == *action)
            .count()
    }

    /// Waits until `is_done` is true for the node's steps so far.
    pub fn wait_until(&mut self, what: &str, is_done: impl Fn(&[Step]) -> bool) -> Result<()> {
        let steps = &mut self.steps;
        let seen = &mut self.seen;
        self.runtime
            .block_on(async {
                tokio::time::timeout(SYNC_TIMEOUT, async {
                    while !is_done(seen) {
                        match steps.recv().await {
                            Some(step) => seen.push(step),
                            None => break,
                        }
                    }
                })
                .await
            })
            .wrap_err_with(|| format!("the node did not {what}"))?;

        Ok(())
    }

    /// Waits until `count` of the node's steps are `action`, counting from its start.
    pub fn wait_for_steps(&mut self, action: &Action, count: usize) -> Result<()> {
        let steps = &mut self.steps;
        let seen = &mut self.seen;
        self.runtime
            .block_on(async {
                tokio::time::timeout(SYNC_TIMEOUT, async {
                    while seen.iter().filter(|step| step.action == *action).count() < count {
                        match steps.recv().await {
                            Some(step) => seen.push(step),
                            None => break,
                        }
                    }
                })
                .await
            })
            .wrap_err_with(|| format!("the node did not take {count} steps {action:?}"))?;

        Ok(())
    }

    /// Stops the node, closes its database, and returns the steps that it took.
    pub fn stop(self) -> Vec<Step> {
        let Self {
            mut steps,
            verifier,
            state,
            seen,
            chain_tip,
            read_state,
            sync_status,
            runtime,
        } = self;

        drop((chain_tip, read_state, sync_status, verifier, state));
        // This waits for the node's threads. The last one to drop its state handle waits until the
        // database is closed, so another node can open it.
        drop(runtime);

        seen.into_iter()
            .chain(iter::from_fn(|| steps.try_recv().ok()))
            .collect()
    }
}
