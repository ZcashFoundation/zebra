//! Tests for the header writer: appending, forks, and rejections.

use std::sync::Arc;

use chrono::Duration;

use zebra_chain::{
    block::{self, genesis::regtest_genesis_block, Block, Height},
    parameters::{
        testnet::{self, ConfiguredActivationHeights, ConfiguredCheckpoints, RegtestParameters},
        Network,
    },
    work::difficulty::CompactDifficulty,
};

use crate::constants::MAX_BLOCK_REORG_HEIGHT;

use crate::{
    service::{
        check::{difficulty::MAX_POW_ADJUSTMENT_BLOCK_SPAN, AdjustedDifficulty},
        finalized_state::{DiskWriteBatch, FinalizedState, ZebraDb},
        read,
    },
    tests::FakeChainHelper,
    CheckpointVerifiedBlock, Config,
};

use super::{
    check_contexts, collect_stale_headers, drop_headers_off_the_checkpoints, reject_header,
    CommitHeadersError, HeaderWriteMessage, HeaderWriter, HeadersCommitted, RejectHeaderError,
    RejectedHeaders, MAX_QUEUED_HEADER_WRITES, MAX_REJECTED_HEADERS,
};

/// Commits `headers` with no rejected headers.
fn commit_headers(
    db: &ZebraDb,
    network: &Network,
    headers: Vec<Arc<block::Header>>,
) -> Result<HeadersCommitted, CommitHeadersError> {
    super::commit_headers(db, network, &RejectedHeaders::default(), headers)
}

fn regtest() -> Network {
    Network::new_regtest(RegtestParameters::default())
}

/// A Regtest state with only the genesis block.
fn genesis_state(network: &Network) -> (FinalizedState, Arc<Block>) {
    let mut state = FinalizedState::new_with_debug(&Config::ephemeral(), network, true, false)
        .expect("opening an ephemeral database should succeed");

    let genesis = regtest_genesis_block();
    state
        .commit_finalized_direct(
            CheckpointVerifiedBlock::from(genesis.clone()).into(),
            None,
            "header writer test",
        )
        .expect("the genesis block is valid");

    (state, genesis)
}

/// `count` synthetic Regtest headers on fork `fork`, above `parent` at
/// `parent_height`. Regtest has a fixed difficulty and no maximum block time,
/// so headers 75 seconds apart pass the contextual checks.
fn headers_above(
    parent: &block::Header,
    parent_height: Height,
    count: u32,
    fork: u8,
) -> Vec<Arc<block::Header>> {
    let mut previous = *parent;
    let mut headers = Vec::new();

    for offset in 1..=count {
        let height = parent_height.0 + offset;
        let mut header = previous;
        header.previous_block_hash = previous.hash();
        header.time = parent.time + Duration::seconds(75 * i64::from(offset));
        header.nonce[0] = fork;
        header.nonce[1..5].copy_from_slice(&height.to_le_bytes());

        headers.push(Arc::new(header));
        previous = header;
    }

    headers
}

fn tip_of(headers: &[Arc<block::Header>], height: u32) -> (Height, block::Hash) {
    (
        Height(height),
        headers.last().expect("headers are not empty").hash(),
    )
}

#[test]
fn batches_append_and_skip_known_headers() {
    let _init_guard = zebra_test::init();

    let network = regtest();
    let (state, genesis) = genesis_state(&network);
    let chain = headers_above(&genesis.header, Height(0), 8, 0);

    assert_eq!(
        commit_headers(&state.db, &network, chain[..5].to_vec()),
        Ok(HeadersCommitted {
            tip: tip_of(&chain[..5], 5),
            added: 5,
            reorged: false,
        })
    );

    // An overlapping batch only adds the new headers.
    assert_eq!(
        commit_headers(&state.db, &network, chain[3..8].to_vec()),
        Ok(HeadersCommitted {
            tip: tip_of(&chain, 8),
            added: 3,
            reorged: false,
        })
    );

    // A batch the chain already has changes nothing.
    assert_eq!(
        commit_headers(&state.db, &network, chain[..2].to_vec()),
        Ok(HeadersCommitted {
            tip: tip_of(&chain, 8),
            added: 0,
            reorged: false,
        })
    );

    assert_eq!(state.db.header_chain_tip(), Some(tip_of(&chain, 8)));
    assert_eq!(
        read::header_chain_hashes(&state.db, &[genesis.hash()], 100),
        Some((
            Height(1),
            chain.iter().map(|header| header.hash()).collect()
        ))
    );
    assert_eq!(
        read::header_chain_hashes(&state.db, &[chain[5].hash()], 1),
        Some((Height(7), vec![chain[6].hash()]))
    );

    let locator = read::header_locator(&state.db, &network);
    assert_eq!(locator.first(), Some(&tip_of(&chain, 8)));
    assert_eq!(locator.last(), Some(&(Height(0), genesis.hash())));
}

#[test]
fn disconnected_and_invalid_batches_are_rejected() {
    let _init_guard = zebra_test::init();

    let network = regtest();
    let (state, genesis) = genesis_state(&network);
    let chain = headers_above(&genesis.header, Height(0), 4, 0);

    let error = commit_headers(&state.db, &network, chain[2..].to_vec())
        .expect_err("the parent is unknown");
    assert!(matches!(error, CommitHeadersError::Disconnected { .. }));
    assert!(!error.is_misbehavior());

    let gap = vec![chain[0].clone(), chain[2].clone()];
    let error = commit_headers(&state.db, &network, gap).expect_err("the batch has a gap");
    assert_eq!(
        error,
        CommitHeadersError::NotContiguous { height: Height(2) }
    );
    assert!(error.is_misbehavior());

    // A header at or before the median-time-past of its parents.
    let mut early = *chain[0];
    early.time = genesis.header.time;
    let error = commit_headers(&state.db, &network, vec![Arc::new(early)])
        .expect_err("the header is too early");
    assert!(
        matches!(
            error,
            CommitHeadersError::InvalidContext {
                height: Height(1),
                ..
            }
        ),
        "{error:?}"
    );
    assert!(error.is_misbehavior());

    assert_eq!(
        commit_headers(&state.db, &network, Vec::new()),
        Err(CommitHeadersError::Empty)
    );
    assert_eq!(
        state.db.header_chain_tip(),
        Some((Height(0), genesis.hash()))
    );
}

#[test]
fn a_missing_context_header_is_retryable() {
    let _init_guard = zebra_test::init();

    let network = regtest();
    let (state, genesis) = genesis_state(&network);
    let chain = headers_above(&genesis.header, Height(0), 6, 0);

    commit_headers(&state.db, &network, chain[..5].to_vec())
        .expect("the headers extend the genesis block");

    // Leave a hole at height 3, below the parent of the next batch.
    let mut batch = DiskWriteBatch::new();
    batch.prepare_header_chain_truncate(&state.db, Height(3));
    batch.prepare_header_chain_append(&state.db, Height(4), &chain[3..5]);
    state
        .db
        .write_batch(batch)
        .expect("writing to an ephemeral database should succeed");

    let error = commit_headers(&state.db, &network, chain[5..].to_vec())
        .expect_err("a context header is missing");
    assert_eq!(
        error,
        CommitHeadersError::MissingContext {
            fork_parent: Height(5)
        }
    );
    assert!(!error.is_misbehavior());
}

#[test]
fn a_fork_with_more_work_replaces_the_stored_headers() {
    let _init_guard = zebra_test::init();

    let network = regtest();
    let (state, genesis) = genesis_state(&network);
    let chain = headers_above(&genesis.header, Height(0), 5, 0);
    commit_headers(&state.db, &network, chain.clone()).expect("the chain is valid");

    // A shorter fork at height 2, with less work, is not stored.
    let shorter = headers_above(&chain[1], Height(2), 2, 1);
    let error = commit_headers(&state.db, &network, shorter).expect_err("the fork has less work");
    assert_eq!(
        error,
        CommitHeadersError::LessWork {
            fork_parent: Height(2)
        }
    );
    assert!(!error.is_misbehavior());

    // An equal-work fork is not stored either: the first chain wins ties.
    let equal = headers_above(&chain[1], Height(2), 3, 2);
    assert!(matches!(
        commit_headers(&state.db, &network, equal),
        Err(CommitHeadersError::LessWork { .. })
    ));
    assert_eq!(state.db.header_chain_tip(), Some(tip_of(&chain, 5)));

    // A longer fork, sent with the shared headers below it, replaces the
    // stored headers above the fork point.
    let longer = headers_above(&chain[1], Height(2), 4, 3);
    let mut batch = chain[..2].to_vec();
    batch.extend(longer.iter().cloned());
    assert_eq!(
        commit_headers(&state.db, &network, batch),
        Ok(HeadersCommitted {
            tip: tip_of(&longer, 6),
            added: 4,
            reorged: true,
        })
    );

    assert_eq!(
        state.db.header_chain_hash(Height(3)),
        Some(longer[0].hash())
    );
    assert_eq!(state.db.header_chain_height(chain[2].hash()), None);
    assert_eq!(state.db.header_chain_height(chain[4].hash()), None);
    assert_eq!(
        state.db.header_chain_height(longer[3].hash()),
        Some(Height(6))
    );
}

#[test]
fn a_fork_below_the_finalized_tip_is_rejected() {
    let _init_guard = zebra_test::init();

    let network = regtest();
    let (mut state, genesis) = genesis_state(&network);

    // Block 1, committed as a body.
    let block_1 = genesis.make_fake_child();
    state
        .commit_finalized_direct(
            CheckpointVerifiedBlock::from(block_1.clone()).into(),
            None,
            "header writer test",
        )
        .expect("block 1 is valid");

    let fork = headers_above(&genesis.header, Height(0), 3, 1);
    let error = commit_headers(&state.db, &network, fork)
        .expect_err("the fork conflicts with finalized block 1");
    assert_eq!(
        error,
        CommitHeadersError::BelowFinalizedTip {
            height: Height(1),
            finalized_tip: Height(1),
        }
    );
    // The peer can be on the other side of a chain split that is deeper than a reorg.
    assert!(!error.is_misbehavior());

    let above = headers_above(&block_1.header, Height(1), 2, 0);
    commit_headers(&state.db, &network, above).expect("headers above the finalized tip");
}

/// Regtest with checkpoints at genesis and at the heights and hashes of `checkpoints`.
fn regtest_with_checkpoints(checkpoints: &[(Height, block::Hash)]) -> Network {
    let mut list = vec![(Height(0), regtest_genesis_block().hash())];
    list.extend_from_slice(checkpoints);

    Network::new_regtest(RegtestParameters {
        checkpoints: Some(ConfiguredCheckpoints::HeightsAndHashes(list)),
        ..RegtestParameters::default()
    })
}

#[test]
fn a_fork_deeper_than_a_reorg_with_more_work_replaces_the_stored_headers() {
    let _init_guard = zebra_test::init();

    let network = regtest();
    let (state, genesis) = genesis_state(&network);

    // A peer stores a chain first, deeper than any block chain reorg.
    let depth = MAX_BLOCK_REORG_HEIGHT + 1;
    let first = headers_above(&genesis.header, Height(0), depth, 0);
    commit_headers(&state.db, &network, first).expect("the chain is valid");

    // Regtest headers all have the same work, so a longer fork has more work.
    let fork = headers_above(&genesis.header, Height(0), depth + 1, 1);
    assert_eq!(
        commit_headers(&state.db, &network, fork.clone()),
        Ok(HeadersCommitted {
            tip: tip_of(&fork, depth + 1),
            added: usize::try_from(depth + 1).expect("the depth fits in a usize"),
            reorged: true,
        })
    );

    // A deep fork with less work is still not stored.
    let shorter = headers_above(&genesis.header, Height(0), depth, 2);
    assert_eq!(
        commit_headers(&state.db, &network, shorter),
        Err(CommitHeadersError::LessWork {
            fork_parent: Height(0)
        })
    );
    assert_eq!(state.db.header_chain_tip(), Some(tip_of(&fork, depth + 1)));
}

#[test]
fn a_fork_below_the_last_checkpoint_is_rejected() {
    let _init_guard = zebra_test::init();

    let chain = headers_above(&regtest_genesis_block().header, Height(0), 5, 0);
    let network = regtest_with_checkpoints(&[(Height(3), chain[2].hash())]);
    let (state, genesis) = genesis_state(&network);
    commit_headers(&state.db, &network, chain.clone()).expect("the chain is valid");

    // The fork has more work, but it replaces the checkpointed header at 3.
    let fork = headers_above(&chain[0], Height(1), 10, 1);
    let error = commit_headers(&state.db, &network, fork)
        .expect_err("the fork can't reach the checkpoint at 3");
    assert_eq!(
        error,
        CommitHeadersError::BelowLastCheckpoint {
            fork_parent: Height(1),
            checkpoint: Height(3),
        }
    );
    assert!(!error.is_misbehavior());

    // A fork above the last checkpoint is still chosen by work.
    let fork = headers_above(&chain[2], Height(3), 3, 1);
    assert_eq!(
        commit_headers(&state.db, &network, fork.clone()),
        Ok(HeadersCommitted {
            tip: tip_of(&fork, 6),
            added: 3,
            reorged: true,
        })
    );
    assert_eq!(state.db.header_chain_hash(Height(0)), Some(genesis.hash()));
}

/// A Testnet with the Regtest genesis block, where NU7 is active from block 2. Its difficulty
/// changes with every block. From NU7 the difficulty is averaged over 102 headers, not 17, so the
/// difficulty of a header depends on the 113 headers below it, not on 28.
fn testnet_with_nu7() -> Network {
    let genesis_hash = regtest_genesis_block().hash();

    testnet::Parameters::build()
        .with_genesis_hash(genesis_hash)
        .expect("a block hash is a valid genesis hash")
        .with_slow_start_interval(Height::MIN)
        .with_activation_heights(ConfiguredActivationHeights {
            blossom: Some(1),
            // The checkpoints only have to cover the blocks before Canopy.
            canopy: Some(1),
            nu7: Some(2),
            ..Default::default()
        })
        .expect("the activation heights are in order")
        .with_funding_streams(Vec::new())
        .with_checkpoints(ConfiguredCheckpoints::HeightsAndHashes(vec![(
            Height(0),
            genesis_hash,
        )]))
        .expect("the genesis checkpoint is valid")
        .to_network()
        .expect("the parameters are valid")
}

/// The difficulty of a header at `height` and `time` above `below`, which are in height order,
/// if only the last `context_len` of them count.
fn difficulty_above(
    network: &Network,
    below: &[Arc<block::Header>],
    height: u32,
    time: chrono::DateTime<chrono::Utc>,
    context_len: usize,
) -> CompactDifficulty {
    AdjustedDifficulty::new_from_header_time(
        time,
        Height(height - 1),
        network,
        below
            .iter()
            .rev()
            .take(context_len)
            .map(|header| (header.difficulty_threshold, header.time)),
    )
    .expected_difficulty_threshold()
}

/// After NU7, a header's difficulty is checked against the 113 headers below it, whether they
/// are in the batch or in the database. A header with the difficulty that the 28 headers of the
/// rule before NU7 give is refused.
#[test]
fn the_difficulty_after_nu7_is_checked_against_the_longer_window() {
    const COUNT: usize = 260;
    // The difficulty changes with every block once the chain is longer than the window.
    const CHANGING_FROM: usize = 130;
    const OLD_SPAN: usize = 28;

    let _init_guard = zebra_test::init();

    let network = testnet_with_nu7();
    assert_eq!(MAX_POW_ADJUSTMENT_BLOCK_SPAN, 102 + 11);
    let (state, genesis) = genesis_state(&network);

    // Blocks that come much faster than every 25 seconds, so each one is harder than the last.
    let mut chain = vec![genesis.header.clone()];
    for height in 1..=COUNT {
        let height = u32::try_from(height).expect("the chain is short");
        let mut header = *chain[chain.len() - 1];
        header.previous_block_hash = header.hash();
        header.time += Duration::seconds(1 + i64::from(height % 3));
        header.difficulty_threshold =
            difficulty_above(&network, &chain, height, header.time, usize::MAX);
        chain.push(Arc::new(header));
    }
    // `chain[height]` is the header at `height`.
    assert!(
        chain[CHANGING_FROM..]
            .windows(2)
            .all(|pair| pair[0].difficulty_threshold != pair[1].difficulty_threshold),
        "the difficulty changes with every block"
    );

    // The context is in the batch, then in both, then in the database.
    for batch in [1..=200, 201..=230] {
        commit_headers(&state.db, &network, chain[batch].to_vec()).expect("the headers are valid");
    }
    for header in &chain[231..=240] {
        commit_headers(&state.db, &network, vec![header.clone()]).expect("the header is valid");
    }

    let mut wrong = *chain[241];
    wrong.difficulty_threshold =
        difficulty_above(&network, &chain[..=240], 241, wrong.time, OLD_SPAN);
    assert_ne!(wrong.difficulty_threshold, chain[241].difficulty_threshold);
    let error = commit_headers(&state.db, &network, vec![Arc::new(wrong)])
        .expect_err("the difficulty is the one of a shorter window");
    assert!(
        matches!(
            error,
            CommitHeadersError::InvalidContext {
                height: Height(241),
                ..
            }
        ),
        "{error:?}"
    );

    commit_headers(&state.db, &network, chain[241..].to_vec()).expect("the headers are valid");
    assert_eq!(
        state.db.header_chain_tip(),
        Some((Height(260), chain[COUNT].hash()))
    );
}

/// Stored headers that stop below the next checkpoint are not pinned by it, and nothing checked
/// them. A fork with more work replaces them. Once the headers reach the checkpoint, a fork below
/// it is refused.
#[test]
fn headers_that_stop_below_a_checkpoint_can_be_replaced() {
    let _init_guard = zebra_test::init();

    let chain = headers_above(&regtest_genesis_block().header, Height(0), 5, 0);
    let network = regtest_with_checkpoints(&[(Height(5), chain[4].hash())]);
    let (state, genesis) = genesis_state(&network);

    // Headers of another branch, which can't reach the checkpoint at 5.
    let other = headers_above(&genesis.header, Height(0), 3, 1);
    commit_headers(&state.db, &network, other).expect("nothing checks these headers yet");

    assert_eq!(
        commit_headers(&state.db, &network, chain.clone()),
        Ok(HeadersCommitted {
            tip: tip_of(&chain, 5),
            added: 5,
            reorged: true,
        })
    );

    let fork = headers_above(&chain[1], Height(2), 10, 2);
    assert_eq!(
        commit_headers(&state.db, &network, fork),
        Err(CommitHeadersError::BelowLastCheckpoint {
            fork_parent: Height(2),
            checkpoint: Height(5),
        })
    );
}

/// Headers up to the last checkpoint are pinned by its hash, so their difficulty
/// and time aren't checked, like those of their blocks. A batch that crosses
/// the last checkpoint is checked above it.
#[test]
fn difficulty_and_time_are_checked_above_the_last_checkpoint() {
    let _init_guard = zebra_test::init();

    // Every header has its parent's time, which is too early.
    let genesis = regtest_genesis_block();
    let mut early = headers_above(&genesis.header, Height(0), 5, 0);
    for index in 0..early.len() {
        let previous = index
            .checked_sub(1)
            .map_or(genesis.hash(), |previous| early[previous].hash());
        let header = Arc::make_mut(&mut early[index]);
        header.previous_block_hash = previous;
        header.time = genesis.header.time;
    }

    let network = regtest_with_checkpoints(&[(Height(3), early[2].hash())]);
    let (state, _genesis) = genesis_state(&network);

    let error = commit_headers(&state.db, &network, early.clone())
        .expect_err("header 4 is above the last checkpoint");
    assert!(
        matches!(
            error,
            CommitHeadersError::InvalidContext {
                height: Height(4),
                ..
            }
        ),
        "{error:?}"
    );

    commit_headers(&state.db, &network, early[..3].to_vec())
        .expect("the headers end on the last checkpoint");
    let error = commit_headers(&state.db, &network, early[3..].to_vec())
        .expect_err("header 4 is too early");
    assert!(error.is_misbehavior());

    let valid = headers_above(&early[2], Height(3), 2, 0);
    commit_headers(&state.db, &network, valid).expect("the headers are valid");
}

#[test]
fn headers_off_a_new_checkpoint_are_dropped_at_startup() {
    let _init_guard = zebra_test::init();

    // An older Zebra stored this chain above its last checkpoint, genesis.
    let network = regtest();
    let (state, genesis) = genesis_state(&network);
    let chain = headers_above(&genesis.header, Height(0), 6, 0);
    commit_headers(&state.db, &network, chain.clone()).expect("the chain is valid");

    // A newer Zebra matches the first checkpoint, but not the second.
    let other = headers_above(&genesis.header, Height(0), 6, 1);
    let newer =
        regtest_with_checkpoints(&[(Height(2), chain[1].hash()), (Height(4), other[3].hash())]);
    let kept = Some((Height(2), chain[1].hash()));
    drop_headers_off_the_checkpoints(&state.db, &newer);
    assert_eq!(state.db.header_chain_tip(), kept);

    // Headers that match every checkpoint they reach are kept.
    drop_headers_off_the_checkpoints(&state.db, &newer);
    assert_eq!(state.db.header_chain_tip(), kept);
}

#[test]
fn bodies_that_leave_the_header_chain_drop_the_stored_headers() {
    let _init_guard = zebra_test::init();

    let network = regtest();
    let (mut state, genesis) = genesis_state(&network);
    let chain = headers_above(&genesis.header, Height(0), 3, 7);
    commit_headers(&state.db, &network, chain).expect("the chain is valid");

    // The body chain finalizes another block 1.
    let block_1 = genesis.make_fake_child();
    state
        .commit_finalized_direct(
            CheckpointVerifiedBlock::from(block_1.clone()).into(),
            None,
            "header writer test",
        )
        .expect("block 1 is valid");

    collect_stale_headers(&state.db);

    assert_eq!(
        state.db.header_chain_tip(),
        Some((Height(1), block_1.hash()))
    );
    assert_eq!(state.db.stored_header_tip(), None);
    assert!(state
        .db
        .header_by_height_cf()
        .zs_forward_range_iter(Height(0)..)
        .next()
        .is_none());
}

/// The stored headers are checked before the header writer is returned, and
/// its thread deletes stale ones while it has no batch to commit.
#[test]
fn the_header_writer_collects_stale_headers_without_a_batch() {
    let _init_guard = zebra_test::init();

    let network = regtest();
    let (mut state, genesis) = genesis_state(&network);
    let no_header_rows = |state: &FinalizedState| {
        state
            .db
            .header_by_height_cf()
            .zs_forward_range_iter(Height(0)..)
            .next()
            .is_none()
    };
    let wait_for_no_header_rows = |state: &FinalizedState| {
        for _ in 0..100 {
            if no_header_rows(state) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        false
    };

    // Before the writer starts, the body chain finalizes another block 1.
    let chain = headers_above(&genesis.header, Height(0), 3, 7);
    commit_headers(&state.db, &network, chain).expect("the chain is valid");
    let block_1 = genesis.make_fake_child();
    state
        .commit_finalized_direct(
            CheckpointVerifiedBlock::from(block_1.clone()).into(),
            None,
            "header writer test",
        )
        .expect("block 1 is valid");

    // The check is done when `spawn` returns, so this doesn't wait: the state
    // answers no request from headers that the finalized chain has left.
    let _writer = super::spawn(state.db.clone(), network.clone());
    assert_eq!(
        state.db.header_chain_tip(),
        Some((Height(1), block_1.hash())),
        "the header chain ends at the finalized tip as soon as the writer is returned"
    );
    assert!(
        no_header_rows(&state),
        "the headers are dropped before the writer is returned"
    );

    // While the writer is idle, a row at the finalized tip appears, like the
    // row of a header whose body the block writer just committed.
    let mut batch = crate::service::finalized_state::DiskWriteBatch::new();
    batch.prepare_header_chain_append(&state.db, Height(1), std::slice::from_ref(&block_1.header));
    state.db.write_batch(batch).expect("the write succeeds");
    assert!(!no_header_rows(&state));

    assert!(
        wait_for_no_header_rows(&state),
        "the idle writer drops the stale headers"
    );
}

/// The state service sends batches to the header writer thread, and the read
/// requests see what it stored.
#[tokio::test(flavor = "multi_thread")]
async fn state_service_commits_and_reads_headers() {
    use tower::ServiceExt;

    use crate::{Request, Response};

    let _init_guard = zebra_test::init();

    let network = regtest();
    let (state, _read_state, _latest_chain_tip, _chain_tip_change) =
        crate::init_test_services(&network).await;

    let genesis = regtest_genesis_block();
    state
        .clone()
        .oneshot(Request::CommitCheckpointVerifiedBlock(
            CheckpointVerifiedBlock::from(genesis.clone()),
        ))
        .await
        .expect("the genesis block commits");

    let chain = headers_above(&genesis.header, Height(0), 3, 0);
    let response = state
        .clone()
        .oneshot(Request::CommitHeaders(chain.clone()))
        .await
        .expect("the headers are valid");
    assert_eq!(
        response,
        Response::HeadersCommitted(HeadersCommitted {
            tip: tip_of(&chain, 3),
            added: 3,
            reorged: false,
        })
    );

    let error = state
        .clone()
        .oneshot(Request::CommitHeaders(chain[2..].to_vec()))
        .await
        .err()
        .map(|error| error.to_string());
    assert_eq!(error, None, "a known header is not an error");

    let error = state
        .clone()
        .oneshot(Request::CommitHeaders(
            headers_above(&chain[2], Height(3), 2, 0)[1..].to_vec(),
        ))
        .await
        .expect_err("the batch doesn't connect");
    assert!(matches!(
        error.downcast_ref::<CommitHeadersError>(),
        Some(CommitHeadersError::Disconnected { .. })
    ));

    assert_eq!(
        state.clone().oneshot(Request::HeaderTip).await.ok(),
        Some(Response::HeaderTip(Some(tip_of(&chain, 3))))
    );
    assert_eq!(
        state
            .clone()
            .oneshot(Request::HeaderChainHashes {
                known_blocks: vec![chain[0].hash(), genesis.hash()],
                limit: 10,
            })
            .await
            .ok(),
        Some(Response::HeaderChainHashes(Some((
            Height(2),
            vec![chain[1].hash(), chain[2].hash()]
        ))))
    );
    let Ok(Response::HeaderLocator(locator)) = state.clone().oneshot(Request::HeaderLocator).await
    else {
        panic!("the header locator request returns a locator");
    };
    assert_eq!(locator.first(), Some(&tip_of(&chain, 3)));
}

/// Above the last checkpoint, the stored header chain runs at most
/// `MAX_HEADER_LOOKAHEAD` past the finalized tip's reorg window, so every fork
/// competes with fewer stored headers than one batch can hold.
#[test]
fn stored_headers_stop_at_the_lookahead_limit() {
    let _init_guard = zebra_test::init();

    let network = regtest();
    let (state, genesis) = genesis_state(&network);
    let limit = MAX_BLOCK_REORG_HEIGHT + super::MAX_HEADER_LOOKAHEAD;
    let batch = u32::try_from(super::MAX_COMMIT_HEADERS).expect("the batch limit fits in a u32");

    let chain = headers_above(&genesis.header, Height(0), batch + 1, 0);
    let _ = commit_headers(
        &state.db,
        &network,
        chain[..super::MAX_COMMIT_HEADERS].to_vec(),
    );
    let _ = commit_headers(
        &state.db,
        &network,
        chain[super::MAX_COMMIT_HEADERS..].to_vec(),
    );
    assert_eq!(
        state.db.header_chain_tip(),
        Some(tip_of(&chain[..limit as usize], limit)),
        "a batch that crosses the limit stores the headers below it"
    );

    // A fork from genesis that also crosses the limit only ties the stored
    // headers up to it, so the stored chain stays.
    let fork = headers_above(&genesis.header, Height(0), batch, 1);
    assert_eq!(
        commit_headers(&state.db, &network, fork),
        Err(CommitHeadersError::LessWork {
            fork_parent: Height(0)
        })
    );

    // Headers above the limit are not stored until the limit moves up.
    let above = headers_above(&chain[limit as usize - 1], Height(limit), 1, 0);
    let error =
        commit_headers(&state.db, &network, above).expect_err("the header is above the limit");
    assert_eq!(
        error,
        CommitHeadersError::AboveLookahead {
            height: Height(limit + 1),
            limit: Height(limit),
        }
    );
    assert!(!error.is_misbehavior());
}

/// A fork that crosses the lookahead limit replaces a shorter stored chain,
/// and stores only its headers up to the limit.
#[test]
fn a_fork_across_the_lookahead_limit_replaces_a_shorter_chain() {
    let _init_guard = zebra_test::init();

    let network = regtest();
    let (state, genesis) = genesis_state(&network);
    let limit = MAX_BLOCK_REORG_HEIGHT + super::MAX_HEADER_LOOKAHEAD;
    let batch = u32::try_from(super::MAX_COMMIT_HEADERS).expect("the batch limit fits in a u32");

    let stored = headers_above(&genesis.header, Height(0), 1000, 0);
    commit_headers(&state.db, &network, stored).expect("the chain is valid");

    let fork = headers_above(&genesis.header, Height(0), batch, 1);
    assert_eq!(
        commit_headers(&state.db, &network, fork.clone()),
        Ok(HeadersCommitted {
            tip: tip_of(&fork[..limit as usize], limit),
            added: limit as usize,
            reorged: true,
        })
    );
}

/// Stored headers that stop below a newer Zebra's checkpoint, on a fork above
/// the last checkpoint they match, are dropped at startup, so the honest span
/// to that checkpoint can be stored.
#[test]
fn a_shorter_fork_below_a_new_checkpoint_is_dropped_at_startup() {
    let _init_guard = zebra_test::init();

    // An older Zebra with no checkpoints above genesis stored a fork that ends at 6.
    let network = regtest();
    let (state, genesis) = genesis_state(&network);
    let chain = headers_above(&genesis.header, Height(0), 6, 0);
    commit_headers(&state.db, &network, chain.clone()).expect("the chain is valid");

    // The honest chain leaves it above 3, and a newer Zebra checkpoints 2 and 10.
    let tail = headers_above(&chain[2], Height(3), 7, 1);
    let newer =
        regtest_with_checkpoints(&[(Height(2), chain[1].hash()), (Height(10), tail[6].hash())]);
    drop_headers_off_the_checkpoints(&state.db, &newer);
    assert_eq!(
        state.db.header_chain_tip(),
        Some((Height(2), chain[1].hash()))
    );

    // The span from the checkpoint at 2 to the one at 10 can now be stored.
    let mut span = vec![chain[2].clone()];
    span.extend(tail.iter().cloned());
    assert_eq!(
        commit_headers(&state.db, &newer, span).map(|committed| committed.tip),
        Ok(tip_of(&tail, 10))
    );
}

/// Regtest without a network upgrade at any test height, so synthetic blocks
/// can be finalized with any commitment bytes.
fn regtest_without_upgrades() -> Network {
    Network::new_regtest(
        ConfiguredActivationHeights {
            overwinter: Some(100_000),
            ..Default::default()
        }
        .into(),
    )
}

/// `count` synthetic blocks above `genesis`, 75 seconds apart, so their headers
/// pass the contextual checks.
fn blocks_above(genesis: &Arc<Block>, count: usize) -> Vec<Arc<Block>> {
    std::iter::successors(Some(genesis.clone()), |parent| {
        let mut block = parent.make_fake_child();
        let block_mut = Arc::make_mut(&mut block);
        Arc::make_mut(&mut block_mut.header).time += Duration::seconds(75);
        Some(block)
    })
    .skip(1)
    .take(count)
    .collect()
}

/// Calls `check` again and again while another thread finalizes `blocks`, as
/// the block writer does.
fn check_while_finalizing(
    state: &mut FinalizedState,
    blocks: &[Arc<Block>],
    mut check: impl FnMut(&ZebraDb),
) {
    let db = state.db.clone();

    std::thread::scope(|scope| {
        let block_writer = scope.spawn(|| {
            for block in blocks {
                state
                    .commit_finalized_direct(
                        CheckpointVerifiedBlock::from(block.clone()).into(),
                        None,
                        "header writer test",
                    )
                    .expect("the synthetic blocks are valid checkpoint blocks");
            }
        });

        while !block_writer.is_finished() {
            check(&db);
        }
    });
}

/// A header stays on the header chain while its block is finalized and its
/// stored row is collected.
#[test]
fn a_stored_header_is_found_while_its_block_is_finalized() {
    let _init_guard = zebra_test::init();

    let network = regtest_without_upgrades();
    let (mut state, genesis) = genesis_state(&network);
    let blocks = blocks_above(&genesis, 300);
    let headers: Vec<_> = blocks.iter().map(|block| block.header.clone()).collect();
    commit_headers(&state.db, &network, headers).expect("the headers extend the genesis block");

    // The header writer's part, on its own thread.
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let db = state.db.clone();
    let header_writer = std::thread::spawn(move || {
        while stopped.try_recv() == Err(std::sync::mpsc::TryRecvError::Empty) {
            collect_stale_headers(&db);
        }
    });

    check_while_finalizing(&mut state, &blocks, |db| {
        let finalized_tip = db.finalized_tip_height().expect("genesis is finalized");
        // Heights fit in a usize, and the block at index `i` has height `i + 1`.
        let Some(next) = blocks.get(finalized_tip.0 as usize) else {
            return;
        };

        assert_eq!(
            db.header_chain_height(next.hash()),
            finalized_tip.next().ok(),
            "the header above {finalized_tip:?} is on the header chain"
        );
    });

    drop(stop);
    header_writer.join().expect("the collections succeed");
}

/// An honest batch is stored, and its peer isn't blamed, while the block writer
/// finalizes the blocks of the batch's own headers.
#[test]
fn a_batch_is_stored_while_its_blocks_are_finalized() {
    let _init_guard = zebra_test::init();

    let network = regtest_without_upgrades();
    let (mut state, genesis) = genesis_state(&network);
    let blocks = blocks_above(&genesis, 300);
    let headers: Vec<_> = blocks.iter().map(|block| block.header.clone()).collect();

    check_while_finalizing(&mut state, &blocks, |db| {
        // Only the finalized chain is on the header chain, so the batch starts
        // at the next height the block writer finalizes.
        let mut batch = DiskWriteBatch::new();
        batch.prepare_header_chain_truncate(db, Height(0));
        db.write_batch(batch).expect("the write succeeds");

        // Heights fit in a usize, and the header at index `i` has height `i + 1`.
        let finalized_tip = db.finalized_tip_height().expect("genesis is finalized");
        let batch: Vec<_> = headers[finalized_tip.0 as usize..]
            .iter()
            .take(3)
            .cloned()
            .collect();
        if batch.is_empty() {
            return;
        }

        let result = commit_headers(db, &network, batch);
        assert!(
            result.is_ok(),
            "the batch extends the finalized chain at {finalized_tip:?}: {result:?}"
        );
    });
}

/// If the block writer finalizes another branch below the stored headers while
/// a batch is checked, the batch isn't checked against a mix of both branches.
#[test]
fn headers_from_two_branches_are_not_a_context() {
    let _init_guard = zebra_test::init();

    let network = regtest();
    let (mut state, genesis) = genesis_state(&network);
    let chain = headers_above(&genesis.header, Height(0), 4, 7);
    commit_headers(&state.db, &network, chain[..3].to_vec()).expect("the chain is valid");
    check_contexts(&state.db, &network, Height(3), &chain[3..]).expect("the header is valid");

    // Another block 1 is finalized, and the header writer hasn't collected the
    // stored headers above it yet.
    let block_1 = genesis.make_fake_child();
    state
        .commit_finalized_direct(
            CheckpointVerifiedBlock::from(block_1.clone()).into(),
            None,
            "header writer test",
        )
        .expect("block 1 is valid");
    assert_eq!(
        state.db.any_header(Height(1)),
        Some(block_1.header.clone()),
        "the context crosses from the stored branch to the finalized one"
    );

    let error = check_contexts(&state.db, &network, Height(3), &chain[3..])
        .expect_err("the context isn't one chain");
    assert_eq!(
        error,
        CommitHeadersError::MissingContext {
            fork_parent: Height(3)
        }
    );
    assert!(!error.is_misbehavior());
}

/// When the header writer's queue is full, the state service refuses a batch at
/// once. It takes batches again when the writer has made room.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_queue_refuses_a_batch_without_waiting() {
    use futures::FutureExt;
    use tower::Service;

    use crate::{service::StateService, Request};

    let _init_guard = zebra_test::init();

    let network = regtest();
    let (mut state, _read_state, _latest_chain_tip, _chain_tip_change) =
        StateService::new(Config::ephemeral(), &network, Height::MAX, 0).await;

    // A header writer that is stuck: it never takes a batch from its queue.
    let (sender, receiver) = std::sync::mpsc::sync_channel(MAX_QUEUED_HEADER_WRITES);
    state.header_writer = HeaderWriter {
        sender: Some(sender),
        thread: None,
    };

    let genesis = regtest_genesis_block();
    let mut commit = || {
        state.call(Request::CommitHeaders(headers_above(
            &genesis.header,
            Height(0),
            1,
            0,
        )))
    };
    let error_of = |result: Result<crate::Response, crate::BoxError>| {
        result
            .expect_err("the batch isn't stored")
            .downcast_ref::<CommitHeadersError>()
            .cloned()
    };

    let mut waiting: Vec<_> = (0..MAX_QUEUED_HEADER_WRITES).map(|_| commit()).collect();
    for result in &mut waiting {
        assert!(result.now_or_never().is_none(), "the batch is queued");
    }

    let refused = commit()
        .now_or_never()
        .expect("a refused batch is answered at once");
    let error = error_of(refused).expect("the error is typed");
    assert_eq!(error, CommitHeadersError::QueueFull);
    assert!(!error.is_misbehavior());

    // The writer takes one batch, so there is room for one more.
    let message = receiver.try_recv().expect("the batches are queued");
    let HeaderWriteMessage::Commit { rsp_tx, .. } = message else {
        panic!("only batches were queued: {message:?}");
    };
    let _ = rsp_tx.send(Err(CommitHeadersError::Empty));
    assert_eq!(
        error_of(waiting.remove(0).await),
        Some(CommitHeadersError::Empty)
    );
    waiting.push(commit());
    let refused = commit()
        .now_or_never()
        .expect("a refused batch is answered at once");
    assert_eq!(error_of(refused), Some(CommitHeadersError::QueueFull));

    // When the writer stops, every caller gets an answer.
    drop(receiver);
    waiting.push(commit());
    for result in waiting {
        assert_eq!(
            error_of(result.await),
            Some(CommitHeadersError::WriterStopped)
        );
    }
}

/// Rejecting a stored header deletes it and the headers above it, and the same
/// header isn't stored again. The headers below it stay, and a branch from them
/// can be stored although it has less work than the headers that were cut.
#[test]
fn a_rejected_header_is_cut_and_not_stored_again() {
    let _init_guard = zebra_test::init();

    let network = regtest();
    let (state, genesis) = genesis_state(&network);
    let db = &state.db;
    let chain = headers_above(&genesis.header, Height(0), 6, 0);
    commit_headers(db, &network, chain.clone()).expect("the chain is valid");

    let mut rejected = RejectedHeaders::default();
    let kept = tip_of(&chain[..3], 3);
    assert_eq!(
        reject_header(db, &network, &mut rejected, chain[3].hash()),
        Ok(())
    );
    assert_eq!(db.header_chain_tip(), Some(kept));
    for header in &chain[3..] {
        assert_eq!(db.header_chain_height(header.hash()), None);
    }

    // The whole batch is refused, also when the rejected header isn't its first
    // new header. Its sender isn't to blame.
    let error = super::commit_headers(db, &network, &rejected, chain.clone())
        .expect_err("header 4 was rejected");
    assert_eq!(
        error,
        CommitHeadersError::Rejected {
            height: Height(4),
            hash: chain[3].hash(),
        }
    );
    assert!(!error.is_misbehavior());
    // Without its parent on the chain, a header above it doesn't connect.
    assert!(matches!(
        super::commit_headers(db, &network, &rejected, chain[4..].to_vec()),
        Err(CommitHeadersError::Disconnected { .. })
    ));
    assert_eq!(db.header_chain_tip(), Some(kept));

    let branch = headers_above(&chain[2], Height(3), 1, 1);
    assert_eq!(
        super::commit_headers(db, &network, &rejected, branch.clone()),
        Ok(HeadersCommitted {
            tip: tip_of(&branch, 4),
            added: 1,
            reorged: false,
        })
    );
}

/// A header that isn't on the header chain is remembered too, so its branch
/// can't replace the stored headers later.
#[test]
fn a_rejected_header_off_the_chain_is_remembered() {
    let _init_guard = zebra_test::init();

    let network = regtest();
    let (state, genesis) = genesis_state(&network);
    let chain = headers_above(&genesis.header, Height(0), 2, 0);
    commit_headers(&state.db, &network, chain.clone()).expect("the chain is valid");

    let branch = headers_above(&genesis.header, Height(0), 5, 1);
    let mut rejected = RejectedHeaders::default();
    assert_eq!(
        reject_header(&state.db, &network, &mut rejected, branch[2].hash()),
        Ok(())
    );
    assert_eq!(state.db.header_chain_tip(), Some(tip_of(&chain, 2)));
    assert_eq!(
        super::commit_headers(&state.db, &network, &rejected, branch.clone()),
        Err(CommitHeadersError::Rejected {
            height: Height(3),
            hash: branch[2].hash(),
        })
    );
}

/// A finalized or checkpointed header can't be rejected, and stays usable.
#[test]
fn final_headers_are_not_rejected() {
    let _init_guard = zebra_test::init();

    let network = regtest();
    let (mut state, genesis) = genesis_state(&network);
    let block_1 = genesis.make_fake_child();
    state
        .commit_finalized_direct(
            CheckpointVerifiedBlock::from(block_1.clone()).into(),
            None,
            "header writer test",
        )
        .expect("block 1 is valid");
    let chain = headers_above(&block_1.header, Height(1), 4, 0);
    commit_headers(&state.db, &network, chain.clone()).expect("the chain is valid");

    let mut rejected = RejectedHeaders::default();
    assert_eq!(
        reject_header(&state.db, &network, &mut rejected, block_1.hash()),
        Err(RejectHeaderError::Finalized {
            height: Height(1),
            finalized_tip: Height(1),
        })
    );

    // A checkpoint that isn't stored yet, above the header tip.
    let ahead = block::Hash([7; 32]);
    let checkpointed = regtest_with_checkpoints(&[(Height(9), ahead)]);
    assert_eq!(
        reject_header(&state.db, &checkpointed, &mut rejected, ahead),
        Err(RejectHeaderError::Checkpointed {
            height: Height(9),
            checkpoint: Height(9),
        })
    );

    // The last checkpoint is at height 3, and the chain matches it.
    let checkpointed = regtest_with_checkpoints(&[(Height(3), chain[1].hash())]);
    for (index, height) in [(0, 2), (1, 3)] {
        assert_eq!(
            reject_header(&state.db, &checkpointed, &mut rejected, chain[index].hash()),
            Err(RejectHeaderError::Checkpointed {
                height: Height(height),
                checkpoint: Height(3),
            })
        );
    }

    assert_eq!(state.db.header_chain_tip(), Some(tip_of(&chain, 5)));
    for hash in [block_1.hash(), chain[0].hash(), chain[1].hash(), ahead] {
        assert!(!rejected.contains(&hash), "a final header isn't remembered");
    }
    reject_header(&state.db, &checkpointed, &mut rejected, chain[2].hash())
        .expect("a header above the last checkpoint can be rejected");
}

/// The answer to a rejection has a tip on the finalized chain, also if the
/// finalized chain has just left the stored headers.
#[test]
fn a_rejection_drops_headers_off_the_finalized_chain() {
    let _init_guard = zebra_test::init();

    let network = regtest();
    let (mut state, genesis) = genesis_state(&network);
    let chain = headers_above(&genesis.header, Height(0), 4, 7);
    commit_headers(&state.db, &network, chain.clone()).expect("the chain is valid");

    let block_1 = genesis.make_fake_child();
    state
        .commit_finalized_direct(
            CheckpointVerifiedBlock::from(block_1.clone()).into(),
            None,
            "header writer test",
        )
        .expect("block 1 is valid");

    assert_eq!(
        reject_header(
            &state.db,
            &network,
            &mut RejectedHeaders::default(),
            chain[3].hash()
        ),
        Ok(())
    );
    assert_eq!(
        state.db.header_chain_tip(),
        Some((Height(1), block_1.hash()))
    );
}

/// If the block of a rejected header is finalized after all, batches that
/// contain the header are stored again.
#[test]
fn a_rejected_header_that_is_finalized_does_not_block_the_chain() {
    let _init_guard = zebra_test::init();

    let network = regtest();
    let (mut state, genesis) = genesis_state(&network);
    let block_1 = genesis.make_fake_child();
    let mut rejected = RejectedHeaders::default();
    reject_header(&state.db, &network, &mut rejected, block_1.hash())
        .expect("block 1 isn't finalized yet");

    state
        .commit_finalized_direct(
            CheckpointVerifiedBlock::from(block_1.clone()).into(),
            None,
            "header writer test",
        )
        .expect("block 1 is valid");

    let mut batch = vec![block_1.header.clone()];
    batch.extend(headers_above(&block_1.header, Height(1), 2, 0));
    assert_eq!(
        super::commit_headers(&state.db, &network, &rejected, batch.clone())
            .map(|committed| committed.tip),
        Ok(tip_of(&batch, 3))
    );
}

/// The record of rejected headers has a fixed size, and rejecting a header
/// again doesn't use another place.
#[test]
fn the_oldest_rejected_header_is_forgotten() {
    let hash = |index: usize| {
        let byte = u8::try_from(index).expect("the test hashes fit in a byte");
        block::Hash([byte; 32])
    };

    let mut rejected = RejectedHeaders::default();
    for index in 0..MAX_REJECTED_HEADERS {
        rejected.insert(hash(index));
    }
    assert!(rejected.contains(&hash(0)));

    // Hash 0 becomes the latest, so hash 1 is the oldest.
    rejected.insert(hash(0));
    assert!(rejected.contains(&hash(1)), "nothing was forgotten");

    rejected.insert(hash(MAX_REJECTED_HEADERS));
    assert!(!rejected.contains(&hash(1)));
    for index in (0..=MAX_REJECTED_HEADERS).filter(|index| *index != 1) {
        assert!(rejected.contains(&hash(index)), "hash {index}");
    }
    assert_eq!(rejected.0.len(), MAX_REJECTED_HEADERS);
}

/// The state service sends rejections to the header writer thread, which keeps
/// the record between requests.
#[tokio::test(flavor = "multi_thread")]
async fn state_service_rejects_headers() {
    use tower::ServiceExt;

    use crate::{Request, Response};

    let _init_guard = zebra_test::init();

    let network = regtest();
    let (state, _read_state, _latest_chain_tip, _chain_tip_change) =
        crate::init_test_services(&network).await;

    let genesis = regtest_genesis_block();
    state
        .clone()
        .oneshot(Request::CommitCheckpointVerifiedBlock(
            CheckpointVerifiedBlock::from(genesis.clone()),
        ))
        .await
        .expect("the genesis block commits");

    let chain = headers_above(&genesis.header, Height(0), 3, 0);
    state
        .clone()
        .oneshot(Request::CommitHeaders(chain.clone()))
        .await
        .expect("the headers are valid");

    assert_eq!(
        state
            .clone()
            .oneshot(Request::RejectHeader(chain[1].hash()))
            .await
            .expect("the header isn't final"),
        Response::HeaderRejected
    );

    let error = state
        .clone()
        .oneshot(Request::CommitHeaders(chain.clone()))
        .await
        .expect_err("header 2 was rejected");
    assert_eq!(
        error.downcast_ref::<CommitHeadersError>(),
        Some(&CommitHeadersError::Rejected {
            height: Height(2),
            hash: chain[1].hash(),
        })
    );

    // The operator can have the block checked again. Then its header is stored again.
    // The block writer only answers that request when it has committed the last checkpoint.
    let _ = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        state
            .clone()
            .oneshot(Request::ReconsiderBlock(chain[1].hash())),
    )
    .await;
    state
        .clone()
        .oneshot(Request::CommitHeaders(chain.clone()))
        .await
        .expect("the header isn't rejected any more");

    let error = state
        .clone()
        .oneshot(Request::RejectHeader(genesis.hash()))
        .await
        .expect_err("genesis is finalized");
    assert_eq!(
        error.downcast_ref::<RejectHeaderError>(),
        Some(&RejectHeaderError::Finalized {
            height: Height(0),
            finalized_tip: Height(0),
        })
    );
}
