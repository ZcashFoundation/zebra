//! Scenarios for the header chain, through the state service's requests.
//!
//! The chains are made-up Regtest blocks 75 seconds apart, on a Regtest network without
//! upgrades, so their headers pass the checks of difficulty and time, and their blocks can be
//! committed as checkpoint-verified blocks.

use std::{sync::Arc, time::Duration};

use chrono::Duration as ChronoDuration;
use semver::Version;
use tokio::runtime::Runtime;
use tower::{Service, ServiceExt};

use zebra_chain::{
    block::{self, genesis::regtest_genesis_block, Block, Height},
    parameters::{testnet::ConfiguredActivationHeights, Network},
};

use crate::{
    config::database_format_version_on_disk,
    constants::STATE_DATABASE_KIND,
    service::{
        finalized_state::{FinalizedState, ZebraDb, STATE_COLUMN_FAMILIES_IN_CODE},
        StateService,
    },
    tests::FakeChainHelper,
    BoxError, CheckpointVerifiedBlock, CommitHeadersError, Config, Request, Response,
    MAX_REJECTED_HEADERS,
};

/// The last checkpoint of the block write path in these tests. The header chain itself only
/// has the Regtest genesis checkpoint, so headers above the genesis block are checked in full.
const BLOCK_CHECKPOINT: Height = Height(1_000);

/// How long a test waits for the header writer to delete rows that are no longer needed.
const IDLE_WAIT: Duration = Duration::from_secs(30);

/// Regtest without a network upgrade at the test heights.
fn network() -> Network {
    Network::new_regtest(
        ConfiguredActivationHeights {
            overwinter: Some(100_000),
            ..Default::default()
        }
        .into(),
    )
}

/// The Regtest genesis block and `len` made-up blocks above it.
fn chain(len: usize) -> Vec<Arc<Block>> {
    let genesis = regtest_genesis_block();
    let mut blocks = vec![genesis.clone()];
    blocks.extend(branch(&genesis, len, 0));
    blocks
}

/// `len` made-up blocks above `parent`, marked with `tag` so that branches differ.
fn branch(parent: &Arc<Block>, len: usize, tag: u8) -> Vec<Arc<Block>> {
    let mut blocks = Vec::new();
    let mut previous = parent.clone();
    for _ in 0..len {
        let mut block = previous.make_fake_child();
        let header = Arc::make_mut(&mut Arc::make_mut(&mut block).header);
        header.time = previous.header.time + ChronoDuration::seconds(75);
        header.nonce[31] = tag;
        blocks.push(block.clone());
        previous = block;
    }
    blocks
}

fn headers_of(blocks: &[Arc<Block>]) -> Vec<Arc<block::Header>> {
    blocks.iter().map(|block| block.header.clone()).collect()
}

fn hashes_of(blocks: &[Arc<Block>]) -> Vec<block::Hash> {
    blocks.iter().map(|block| block.hash()).collect()
}

/// A state service, driven from a test that is not async.
struct Node {
    state: StateService,
    /// Runs the state's tasks. Declared last, so it is dropped after the state.
    runtime: Runtime,
}

impl Node {
    fn start(config: Config) -> Node {
        let runtime = Runtime::new().expect("a test can start a runtime");
        let (state, _, _, _) =
            runtime.block_on(StateService::new(config, &network(), BLOCK_CHECKPOINT, 0));
        Node { state, runtime }
    }

    fn call(&mut self, request: Request) -> Result<Response, BoxError> {
        let state = &mut self.state;
        self.runtime
            .block_on(async { state.ready().await?.call(request).await })
    }

    /// Commits `block` as a checkpoint-verified block, and waits until it is on disk.
    fn commit_block(&mut self, block: &Arc<Block>) {
        let receiver = {
            // Queueing a block can start a task.
            let _runtime = self.runtime.enter();
            self.state
                .queue_and_commit_to_finalized_state(CheckpointVerifiedBlock::from(block.clone()))
        };
        let committed = receiver
            .blocking_recv()
            .expect("the block write task answers");
        assert_eq!(committed.expect("the block commits"), block.hash());
    }

    fn commit_headers(
        &mut self,
        blocks: &[Arc<Block>],
    ) -> Result<(Height, block::Hash), CommitHeadersError> {
        match self.call(Request::CommitHeaders(headers_of(blocks))) {
            Ok(Response::HeadersCommitted(committed)) => Ok(committed.tip),
            Ok(other) => panic!("unexpected response {other:?}"),
            Err(error) => Err(*error
                .downcast::<CommitHeadersError>()
                .expect("a header batch fails with a CommitHeadersError")),
        }
    }

    fn header_tip(&mut self) -> Option<(Height, block::Hash)> {
        match self.call(Request::HeaderTip) {
            Ok(Response::HeaderTip(tip)) => tip,
            other => panic!("unexpected response {other:?}"),
        }
    }

    fn header_chain_hashes(
        &mut self,
        known_blocks: Vec<block::Hash>,
    ) -> Option<(Height, Vec<block::Hash>)> {
        let request = Request::HeaderChainHashes {
            known_blocks,
            limit: 10_000,
        };
        match self.call(request) {
            Ok(Response::HeaderChainHashes(hashes)) => hashes,
            other => panic!("unexpected response {other:?}"),
        }
    }

    fn reject_header(&mut self, hash: block::Hash) -> Result<Response, BoxError> {
        self.call(Request::RejectHeader(hash))
    }

    fn db(&self) -> &ZebraDb {
        &self.state.read_service.db
    }

    fn finalized_tip(&self) -> (Height, block::Hash) {
        self.db().tip().expect("the genesis block is committed")
    }

    /// Fails unless the header chain holds every hash of `chain` from the finalized tip to the
    /// header tip, and nothing else.
    fn assert_no_gap(&mut self, chain: &[Arc<Block>], header_tip: u32) {
        let (finalized_height, finalized_hash) = self.finalized_tip();
        let tip = header_tip.max(finalized_height.0);
        assert_eq!(
            self.header_tip(),
            Some((Height(tip), chain[tip as usize].hash())),
            "the header tip is the highest stored header, or the finalized tip"
        );
        assert_eq!(
            self.header_chain_hashes(vec![finalized_hash]),
            Some((
                Height(finalized_height.0 + 1),
                hashes_of(&chain[finalized_height.0 as usize + 1..=tip as usize])
            )),
            "every header from the finalized tip to the header tip is on the header chain"
        );
    }

    /// Waits until the header writer has deleted every row at or below the finalized tip.
    fn assert_no_stale_rows_after_idling(&self) {
        let deadline = std::time::Instant::now() + IDLE_WAIT;
        loop {
            let (finalized_height, _) = self.finalized_tip();
            let lowest = self
                .db()
                .header_by_height_cf()
                .zs_first_key_value()
                .map(|(height, _)| height);
            let stale_hashes = self
                .db()
                .height_by_header_hash_cf()
                .zs_forward_range_iter(..)
                .filter(|(_, height)| *height <= finalized_height)
                .count();
            if lowest.is_none_or(|lowest| lowest > finalized_height) && stale_hashes == 0 {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "rows at or below the finalized tip {finalized_height:?} stayed: the lowest \
                 header row is at {lowest:?}, and {stale_hashes} hash rows are stale"
            );
            self.runtime
                .block_on(async { tokio::time::sleep(Duration::from_millis(50)).await });
        }
    }
}

/// A small deterministic random number generator, so each round of a test differs.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n
    }
}

/// Headers are written while blocks are finalized, in many orders. After every step no header is
/// missing between the finalized tip and the header tip, and once the header writer idles no row
/// stays at or below the finalized tip.
#[test]
fn headers_stay_whole_while_blocks_are_finalized() {
    const LEN: usize = 120;

    let _init_guard = zebra_test::init();
    let chain = chain(LEN);

    for round in 0..10 {
        let mut rng = Rng(round);
        let mut node = Node::start(Config::ephemeral());
        node.commit_block(&chain[0]);

        let mut header_tip = 0;
        let mut finalized = 0;
        while finalized < LEN {
            let can_write_headers = header_tip.max(finalized) < LEN;
            if can_write_headers && rng.below(2) == 0 {
                // A batch starts at the header tip, or at the finalized tip if it passed it.
                let first = header_tip.max(finalized) + 1;
                let last = (first + rng.below(30) as usize).min(LEN);
                let tip = node
                    .commit_headers(&chain[first..=last])
                    .unwrap_or_else(|e| panic!("round {round}: headers {first}..={last}: {e}"));
                assert_eq!(tip.0, Height(last as u32), "round {round}");
                header_tip = last;
            } else {
                let last = (finalized + 1 + rng.below(20) as usize).min(LEN);
                for block in &chain[finalized + 1..=last] {
                    node.commit_block(block);
                }
                finalized = last;
            }
            node.assert_no_gap(&chain, header_tip as u32);
        }

        node.assert_no_stale_rows_after_idling();
    }
}

/// `HeaderChainHashes` starts after the first hash of the locator that is on the header chain,
/// whether its block is finalized or only its header is stored. It is `None` when no hash of the
/// locator is on the header chain, and empty at the header tip.
#[test]
fn header_chain_hashes_start_after_the_locator() {
    let _init_guard = zebra_test::init();
    let chain = chain(60);
    let all = hashes_of(&chain);
    let mut node = Node::start(Config::ephemeral());
    for block in &chain[..=10] {
        node.commit_block(block);
    }
    node.commit_headers(&chain[11..=60])
        .expect("headers above the finalized tip are stored");

    let off_the_line = block::Hash([0xaa; 32]);
    let fork = branch(&chain[20], 1, 7);

    assert_eq!(
        node.header_chain_hashes(vec![off_the_line, all[30], all[3]]),
        Some((Height(31), all[31..].to_vec())),
        "after the first stored header in the locator"
    );
    assert_eq!(
        node.header_chain_hashes(vec![off_the_line, all[3]]),
        Some((Height(4), all[4..].to_vec())),
        "after a finalized block"
    );
    assert_eq!(
        node.header_chain_hashes(vec![all[10]]),
        Some((Height(11), all[11..].to_vec())),
        "after the finalized tip"
    );
    assert_eq!(
        node.header_chain_hashes(vec![all[60]]),
        Some((Height(61), Vec::new())),
        "empty at the header tip"
    );
    assert_eq!(
        node.header_chain_hashes(vec![off_the_line, fork[0].hash()]),
        None,
        "none off the header chain"
    );
}

/// After `RejectHeader`, the same headers are refused, without calling it misbehavior. A
/// branch without the rejected hash is accepted.
#[test]
fn rejected_headers_are_refused_and_another_branch_is_accepted() {
    const REJECTED: usize = 40;

    let _init_guard = zebra_test::init();
    let chain = chain(60);
    let mut node = Node::start(Config::ephemeral());
    node.commit_block(&chain[0]);
    node.commit_headers(&chain[1..=60])
        .expect("the headers are stored");

    node.reject_header(chain[REJECTED].hash())
        .expect("a stored header above the finalized tip can be rejected");
    assert_eq!(
        node.header_tip(),
        Some((Height(REJECTED as u32 - 1), chain[REJECTED - 1].hash())),
        "the header chain is cut below the rejected header"
    );

    let error = node
        .commit_headers(&chain[REJECTED..=60])
        .expect_err("the rejected header is refused");
    assert!(
        matches!(error, CommitHeadersError::Rejected { height, hash }
            if height == Height(REJECTED as u32) && hash == chain[REJECTED].hash()),
        "refused as rejected: {error:?}"
    );
    assert!(
        !error.is_misbehavior(),
        "a rejected header is not misbehavior"
    );
    assert_eq!(
        node.header_tip(),
        Some((Height(REJECTED as u32 - 1), chain[REJECTED - 1].hash())),
        "nothing of the refused batch is stored"
    );

    let other = branch(&chain[REJECTED - 1], 5, 9);
    let tip = node
        .commit_headers(&other)
        .expect("a branch without the rejected hash is accepted");
    assert_eq!(tip, (Height(REJECTED as u32 + 4), other[4].hash()));
}

/// The state remembers a bounded number of rejected hashes: after one more, the oldest is
/// forgotten, and the others are still refused.
#[test]
fn the_oldest_of_too_many_rejected_headers_is_forgotten() {
    const TIP: usize = 30;

    let _init_guard = zebra_test::init();
    let chain = chain(TIP);
    let mut node = Node::start(Config::ephemeral());
    node.commit_block(&chain[0]);
    node.commit_headers(&chain[1..=TIP])
        .expect("the headers are stored");

    // One header more than the state remembers, each on a branch of its own above the tip.
    let branches: Vec<Arc<Block>> = (1..=MAX_REJECTED_HEADERS + 1)
        .map(|tag| branch(&chain[TIP], 1, tag as u8).remove(0))
        .collect();
    for header in &branches {
        // These headers are not on the header chain: the state remembers them anyway.
        let _ = node.reject_header(header.hash());
    }

    for refused in &branches[1..] {
        let error = node
            .commit_headers(std::slice::from_ref(refused))
            .expect_err("a remembered rejected header is refused");
        assert!(
            matches!(error, CommitHeadersError::Rejected { .. }),
            "refused as rejected: {error:?}"
        );
    }
    let tip = node
        .commit_headers(&branches[..1])
        .expect("the oldest rejected header is forgotten");
    assert_eq!(tip, (Height(TIP as u32 + 1), branches[0].hash()));
}

/// Opens the database in `config` as the code of the release before the header chain: format
/// 30.0.0, without the header chain's column families.
fn open_as_previous_release(config: &Config) -> FinalizedState {
    let header_column_families = ["header_by_height", "height_by_header_hash"];
    let db = ZebraDb::new(
        config,
        STATE_DATABASE_KIND,
        &Version::new(30, 0, 0),
        &network(),
        // The format change runs, as it does in a node.
        false,
        STATE_COLUMN_FAMILIES_IN_CODE
            .iter()
            .filter(|cf| !header_column_families.contains(cf))
            .map(ToString::to_string),
        false,
    )
    .expect("the previous release opens a database of the next minor version");

    FinalizedState {
        db,
        debug_stop_at_height: None,
    }
}

/// A database with stored headers is opened by the release before the header chain, which commits
/// blocks, then by this release again. It opens each time, and the header rows that are now at or
/// below the finalized tip, or off its chain, are not used.
fn reopened_after_the_previous_release_added_blocks(same_branch: bool) {
    const FINALIZED: usize = 10;
    const STORED: usize = 60;
    const ADDED: usize = 5;

    let _init_guard = zebra_test::init();
    let dir = tempfile::tempdir().expect("a test can make a directory");
    let config = Config {
        cache_dir: dir.path().to_path_buf(),
        ephemeral: false,
        ..Config::default()
    };
    let chain = chain(STORED);

    let mut node = Node::start(config.clone());
    for block in &chain[..=FINALIZED] {
        node.commit_block(block);
    }
    node.commit_headers(&chain[FINALIZED + 1..=STORED])
        .expect("the headers are stored");
    drop(node);

    // The previous release commits blocks, of the stored chain or of another branch.
    let added = if same_branch {
        chain[FINALIZED + 1..=FINALIZED + ADDED].to_vec()
    } else {
        branch(&chain[FINALIZED], ADDED, 5)
    };
    {
        let mut previous = open_as_previous_release(&config);
        for block in &added {
            previous
                .commit_finalized_direct(
                    CheckpointVerifiedBlock::from(block.clone()).into(),
                    None,
                    "previous release",
                )
                .expect("the previous release commits blocks");
        }
    }
    assert_eq!(
        database_format_version_on_disk(&config, STATE_DATABASE_KIND, 30, &network())
            .expect("the version file is readable"),
        Some(Version::new(30, 0, 0)),
        "the previous release marks the database with its own format version"
    );

    let mut node = Node::start(config);
    let tip = added.last().expect("blocks were added");
    assert_eq!(
        node.finalized_tip(),
        (Height((FINALIZED + ADDED) as u32), tip.hash())
    );
    if same_branch {
        node.assert_no_gap(&chain, STORED as u32);
    } else {
        assert_eq!(
            node.header_tip(),
            Some((Height((FINALIZED + ADDED) as u32), tip.hash())),
            "no stored header of the old branch is used"
        );
        assert_eq!(
            node.header_chain_hashes(vec![tip.hash()]),
            Some((Height((FINALIZED + ADDED + 1) as u32), Vec::new()))
        );
        assert_eq!(
            node.header_chain_hashes(vec![chain[STORED].hash()]),
            None,
            "the old branch's headers are off the header chain"
        );
    }
    node.assert_no_stale_rows_after_idling();
}

#[test]
fn reopened_after_the_previous_release_added_blocks_of_the_stored_chain() {
    reopened_after_the_previous_release_added_blocks(true);
}

#[test]
fn reopened_after_the_previous_release_added_blocks_of_another_branch() {
    reopened_after_the_previous_release_added_blocks(false);
}
