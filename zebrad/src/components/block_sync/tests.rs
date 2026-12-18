//! Tests of the engine, with the real state and verifier, and a network that each test scripts.

use std::{collections::HashSet, sync::Arc, time::Duration};

use futures::{future::BoxFuture, FutureExt};
use tokio::{sync::mpsc, time::timeout};

use zebra_chain::{
    block::{self, genesis::regtest_genesis_block, Block, Height},
    chain_tip::ChainTip,
    parameters::{
        testnet::{ConfiguredActivationHeights, ConfiguredCheckpoints, RegtestParameters},
        Network,
    },
    transparent,
};
use zebra_state as zs;

use super::{
    net::{Got, SyncNet},
    BlockSync,
};
use crate::BoxError;

/// How long a sync of a few blocks can take.
const SYNC_TIMEOUT: Duration = Duration::from_secs(60);

/// The Regtest genesis block, and `count` synthetic blocks above it. Their headers commit to their
/// transactions.
pub(super) fn chain(count: u32) -> Vec<Arc<Block>> {
    std::iter::successors(Some(regtest_genesis_block()), |parent| {
        let mut block = parent.as_ref().clone();
        let coinbase = block.transactions[0].as_ref().clone();
        let mut inputs = coinbase.inputs();
        let transparent::Input::Coinbase { height, .. } = &mut inputs[0] else {
            panic!("the first transaction is a coinbase transaction");
        };
        height.0 += 1;
        block.transactions[0] = Arc::new(coinbase.with_transparent_inputs(inputs));

        let merkle_root = block.transactions.iter().map(|tx| tx.hash()).collect();
        let header = Arc::make_mut(&mut block.header);
        header.previous_block_hash = parent.hash();
        header.merkle_root = merkle_root;
        header.time += chrono::Duration::seconds(75);

        Some(Arc::new(block))
    })
    .take(count as usize + 1)
    .collect()
}

/// Regtest with checkpoints at `heights` of `chain`, where no network upgrade is active.
fn network(chain: &[Arc<Block>], heights: &[u32]) -> Network {
    let checkpoints = heights
        .iter()
        .map(|height| (Height(*height), chain[*height as usize].hash()))
        .collect();

    Network::new_regtest(RegtestParameters {
        activation_heights: ConfiguredActivationHeights {
            overwinter: Some(100_000),
            ..Default::default()
        },
        checkpoints: Some(ConfiguredCheckpoints::HeightsAndHashes(checkpoints)),
        ..Default::default()
    })
}

/// What a peer answers to a call for blocks: the number of the call, starting at 0, and the blocks
/// that it has. `None` if it doesn't answer.
type Answer = dyn Fn(usize, Vec<Arc<Block>>) -> Option<Vec<Arc<Block>>> + Send + Sync;

/// A network that serves the blocks and headers of one chain. The sender of an answer is the number
/// of the call.
#[derive(Clone)]
struct TestNet {
    chain: Arc<Vec<Arc<Block>>>,
    answer: Arc<Answer>,
    calls: mpsc::UnboundedSender<Vec<block::Hash>>,
    count: Arc<std::sync::atomic::AtomicUsize>,
    blamed: mpsc::UnboundedSender<usize>,
}

impl SyncNet for TestNet {
    type Sender = usize;

    fn headers(
        &self,
        locator: Vec<block::Hash>,
        stop: Option<block::Hash>,
    ) -> BoxFuture<'static, Result<Got<Arc<block::Header>, usize>, BoxError>> {
        let known = locator
            .iter()
            .find_map(|hash| self.chain.iter().position(|block| block.hash() == *hash))
            .unwrap_or(0);
        let mut items = Vec::new();
        for block in self.chain.iter().skip(known + 1).take(160) {
            items.push(block.header.clone());
            if Some(block.hash()) == stop {
                break;
            }
        }

        async move { Ok(Got { items, from: None }) }.boxed()
    }

    fn blocks(
        &self,
        hashes: Arc<[block::Hash]>,
        _avoid: Vec<usize>,
    ) -> BoxFuture<'static, Result<Got<Arc<Block>, usize>, BoxError>> {
        let call = self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // The receiver is only dropped at the end of a test.
        let _ = self.calls.send(hashes.to_vec());
        let blocks = self
            .chain
            .iter()
            .filter(|block| hashes.contains(&block.hash()))
            .cloned()
            .collect();
        let answer = (self.answer)(call, blocks);

        async move {
            match answer {
                Some(items) => Ok(Got {
                    items,
                    from: Some(call),
                }),
                None => std::future::pending().await,
            }
        }
        .boxed()
    }

    fn blame(&self, sender: usize) {
        let _ = self.blamed.send(sender);
    }

    fn call_size(&self, mean_block_bytes: Option<u64>) -> u32 {
        mean_block_bytes.map_or(1, |_| 4)
    }

    fn open_calls(&self) -> u32 {
        4
    }
}

/// What happened in a sync.
struct Synced {
    /// The hashes of each call for blocks.
    calls: Vec<Vec<block::Hash>>,
    /// The calls whose senders were blamed.
    blamed: Vec<usize>,
}

/// Syncs `chain` up to its last checkpoint, at the last one of `checkpoints`, from a network that
/// answers with `answer`.
async fn sync(
    chain: Vec<Arc<Block>>,
    checkpoints: &[u32],
    answer: impl Fn(usize, Vec<Arc<Block>>) -> Option<Vec<Arc<Block>>> + Send + Sync + 'static,
) -> Synced {
    let network = network(&chain, checkpoints);
    let last = *checkpoints.last().expect("there is a checkpoint");
    let tip = chain[last as usize].hash();

    let (state, read_state, mut chain_tip, _chain_tip_change) =
        zs::init_test_services(&network).await;
    let (verifier, _transactions, _tasks, max_checkpoint_height) =
        zebra_consensus::router::init_test(
            zebra_consensus::Config::default(),
            &network,
            state.clone(),
        )
        .await;
    assert_eq!(max_checkpoint_height, Height(last));

    let (calls_sender, mut calls) = mpsc::unbounded_channel();
    let (blamed_sender, mut blamed) = mpsc::unbounded_channel();
    let net = TestNet {
        chain: Arc::new(chain),
        answer: Arc::new(answer),
        calls: calls_sender,
        count: Arc::default(),
        blamed: blamed_sender,
    };
    let (block_sync, _status) = BlockSync::new(
        &network,
        max_checkpoint_height,
        net,
        verifier,
        state,
        read_state,
        chain_tip.clone(),
    );
    let task = tokio::spawn(block_sync.sync());

    timeout(SYNC_TIMEOUT, async {
        while chain_tip.best_tip_hash() != Some(tip) {
            chain_tip
                .best_tip_changed()
                .await
                .expect("the state is running");
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the sync stopped at {:?}",
            chain_tip.best_tip_height_and_hash()
        )
    });
    task.abort();

    Synced {
        calls: std::iter::from_fn(|| calls.try_recv().ok()).collect(),
        blamed: std::iter::from_fn(|| blamed.try_recv().ok()).collect(),
    }
}

/// With a good network, every block is asked for once, starting with the genesis block.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_asks_for_each_block_once() {
    let _init_guard = zebra_test::init();

    let chain = chain(60);
    let synced = sync(chain.clone(), &[0, 15, 30, 60], |_call, blocks| {
        Some(blocks)
    })
    .await;

    assert_eq!(synced.calls[0], [chain[0].hash()]);
    assert!(
        synced.calls.iter().any(|hashes| hashes.len() > 1),
        "several blocks are asked for at once when their size is known"
    );
    let asked_for: Vec<_> = synced.calls.into_iter().flatten().collect();
    assert_eq!(asked_for.len(), chain.len());
    let asked_for: HashSet<_> = asked_for.into_iter().collect();
    assert_eq!(asked_for.len(), chain.len());
    assert!(synced.blamed.is_empty());
}

/// The sender of a body that doesn't match its header is blamed, and the block comes from another
/// call.
#[tokio::test(flavor = "multi_thread")]
async fn a_body_for_another_header_is_replaced() {
    let _init_guard = zebra_test::init();

    let synced = sync(chain(20), &[0, 10, 20], |call, mut blocks| {
        if call == 5 {
            let block = Arc::make_mut(&mut blocks[0]);
            block.transactions.push(block.transactions[0].clone());
        }
        Some(blocks)
    })
    .await;

    assert_eq!(synced.blamed, [5]);
}

/// A sync finishes although some calls deliver nothing, a part of the blocks, or never end.
#[tokio::test(flavor = "multi_thread")]
async fn missing_blocks_are_asked_for_again() {
    let _init_guard = zebra_test::init();

    let synced = sync(chain(60), &[0, 60], |call, mut blocks| match call % 7 {
        2 => Some(Vec::new()),
        3 => {
            blocks.truncate(1);
            Some(blocks)
        }
        4 => None,
        _ => Some(blocks),
    })
    .await;

    assert!(synced.blamed.is_empty());
}

/// The setting is read by its documented names. The default isn't written to generated configs.
#[test]
fn the_engine_is_chosen_by_name() {
    use crate::components::sync::{Config, SyncEngine};

    for (text, engine) in [
        ("", SyncEngine::ChainSync),
        ("engine = \"chain_sync\"", SyncEngine::ChainSync),
        ("engine = \"headers_first\"", SyncEngine::HeadersFirst),
    ] {
        let config: Config = toml::from_str(text).expect("the config is valid");
        assert_eq!(config.engine, engine);

        let written = toml::to_string(&config).expect("the config can be written");
        assert_eq!(
            written.contains("engine"),
            engine != SyncEngine::default(),
            "{written}"
        );
    }
    toml::from_str::<Config>("engine = \"other\"").expect_err("there is no such engine");
}
