//! Regression tests for non-finalized write notifications.

use std::{sync::atomic::Ordering, time::Duration};

use zebra_chain::{
    amount::NonNegative, block::Block, chain_tip::ChainTip, parameters::Network,
    serialization::ZcashDeserializeInto, value_balance::ValueBalance,
};

use crate::{
    arbitrary::Prepare,
    service::precomputed_trees::REUSED_TREES,
    tests::{setup::new_state_with_mainnet_genesis, FakeChainHelper},
    Config, ContextuallyVerifiedBlock,
};

use super::*;

fn populated_state() -> (NonFinalizedState, FinalizedState, Arc<Block>, Arc<Block>) {
    let network = Network::Mainnet;
    let root: Arc<Block> = Arc::new(network.test_block(653599, 583999).unwrap());
    let child = root.make_fake_child().set_work(10);
    let mut state = NonFinalizedState::new(&network);
    let finalized = FinalizedState::new(&Config::ephemeral(), &network).unwrap();
    finalized.set_finalized_value_pool(ValueBalance::<NonNegative>::fake_populated_pool());
    state
        .commit_new_chain(root.clone().prepare(), &finalized)
        .unwrap();
    state
        .commit_block(child.clone().prepare(), &finalized)
        .unwrap();
    (state, finalized, root, child)
}

/// Closes the block write channels and waits for the block write thread to exit.
///
/// The thread shuts down the database when its channels close. If a test returns without waiting
/// for that, the process can exit while RocksDB is still flushing on that thread, and RocksDB
/// aborts with `pthread lock: Invalid argument` when its static state is destroyed.
async fn join_write_worker(
    sender: BlockWriteSender,
    worker: Option<Arc<std::thread::JoinHandle<()>>>,
) {
    drop(sender);
    let worker = worker.expect("the block write thread was spawned");
    tokio::time::timeout(
        Duration::from_secs(10),
        tokio::task::spawn_blocking(move || {
            Arc::try_unwrap(worker)
                .expect("the test holds the only handle to the block write thread")
                .join()
                .expect("the block write thread does not panic");
        }),
    )
    .await
    .expect("the block write thread exits once its channels close")
    .expect("the join task does not panic");
}

#[test]
fn invalidating_only_root_keeps_chain_channels_available() {
    let _init_guard = zebra_test::init();
    let (mut state, finalized, root, child) = populated_state();
    let before = state.clone();
    let (mut tip_sender, latest, _change) = ChainTipSender::new(None, &Network::Mainnet);
    let (state_sender, state_receiver) = watch::channel(state.clone());

    let result = state.invalidate_block(root.hash());
    update_latest_chain_channels(&state, &finalized.db, &mut tip_sender, &state_sender, None);
    assert!(matches!(result, Err(InvalidateError::OnlyChainRoot(hash)) if hash == root.hash()));
    assert_eq!(latest.best_tip_hash(), Some(child.hash()));
    assert!(state_receiver.borrow().eq_internal_state(&before));
}

#[test]
fn empty_non_finalized_channels_fall_back_to_current_finalized_tip() {
    let _init_guard = zebra_test::init();
    let (finalized, state, genesis) = new_state_with_mainnet_genesis();
    let stale_tip = genesis.block.make_fake_child();
    let (mut tip_sender, latest, mut change) = ChainTipSender::new(None, &Network::Mainnet);
    tip_sender.set_best_non_finalized_tip(ChainTipBlock::from(stale_tip.prepare()));
    change.last_tip_change().unwrap();
    let (state_sender, state_receiver) = watch::channel(state.clone());

    assert_eq!(
        update_latest_chain_channels(&state, &finalized.db, &mut tip_sender, &state_sender, None),
        Some(Height(0))
    );
    assert_eq!(latest.best_tip_hash(), Some(genesis.hash));
    assert!(state_receiver.borrow().is_chain_set_empty());
    let action = change.last_tip_change().unwrap();
    assert!(action.is_reset());
    assert_eq!(action.best_tip_hash(), genesis.hash);

    // Falling back must also allow subsequent finalized-tip notifications.
    let next_finalized = genesis.block.make_fake_child();
    tip_sender.set_finalized_tip(ChainTipBlock::from(next_finalized.clone().prepare()));
    assert_eq!(latest.best_tip_hash(), Some(next_finalized.hash()));
}

#[test]
fn empty_chain_channels_clear_a_stale_tip() {
    let _init_guard = zebra_test::init();
    let (populated, finalized, _root, child) = populated_state();
    let empty = NonFinalizedState::new(&Network::Mainnet);
    let (mut tip_sender, latest, _change) = ChainTipSender::new(None, &Network::Mainnet);
    tip_sender.set_best_non_finalized_tip(ChainTipBlock::from(child.prepare()));
    let (state_sender, state_receiver) = watch::channel(populated);

    assert_eq!(
        update_latest_chain_channels(&empty, &finalized.db, &mut tip_sender, &state_sender, None),
        None
    );
    assert_eq!(latest.best_tip_hash(), None);
    assert!(state_receiver.borrow().is_chain_set_empty());
}

#[tokio::test]
async fn write_worker_survives_rejected_root_invalidation() {
    let _init_guard = zebra_test::init();
    let (state, finalized, root, child) = populated_state();
    let before = state.clone();
    let (tip_sender, latest, mut change) = ChainTipSender::new(None, &Network::Mainnet);
    let (state_sender, mut state_receiver) = watch::channel(state.clone());
    let (sender, _resets, _rejections, worker) =
        BlockWriteSender::spawn(finalized, state, tip_sender, state_sender, false, None);
    let tx = sender.non_finalized.as_ref().unwrap();

    let (rsp_tx, rsp_rx) = oneshot::channel();
    tx.send(NonFinalizedWriteMessage::Invalidate {
        hash: root.hash(),
        rsp_tx,
    })
    .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), rsp_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(result, Err(InvalidateError::OnlyChainRoot(hash)) if hash == root.hash()));
    tokio::time::timeout(Duration::from_secs(10), state_receiver.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(state_receiver.borrow().eq_internal_state(&before));
    tokio::time::timeout(Duration::from_secs(10), change.wait_for_tip_change())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest.best_tip_hash(), Some(child.hash()));

    // Exercise the same worker again: a non-root invalidation must still succeed.
    let (rsp_tx, rsp_rx) = oneshot::channel();
    tx.send(NonFinalizedWriteMessage::Invalidate {
        hash: child.hash(),
        rsp_tx,
    })
    .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), rsp_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.unwrap(), child.hash());
    tokio::time::timeout(Duration::from_secs(10), state_receiver.changed())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), change.wait_for_tip_change())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest.best_tip_hash(), Some(root.hash()));

    join_write_worker(sender, worker).await;
}

#[tokio::test]
async fn write_worker_handles_requests_with_no_non_finalized_chain() {
    let _init_guard = zebra_test::init();
    let (finalized, state, genesis) = new_state_with_mainnet_genesis();
    let (tip_sender, latest, mut change) = ChainTipSender::new(None, &Network::Mainnet);
    let (state_sender, mut state_receiver) = watch::channel(state.clone());
    let (sender, _resets, _rejections, worker) =
        BlockWriteSender::spawn(finalized, state, tip_sender, state_sender, false, None);
    let tx = sender.non_finalized.as_ref().unwrap();

    let (rsp_tx, rsp_rx) = oneshot::channel();
    tx.send(NonFinalizedWriteMessage::Invalidate {
        hash: genesis.hash,
        rsp_tx,
    })
    .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), rsp_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(result, Err(InvalidateError::BlockNotFound(_))));
    tokio::time::timeout(Duration::from_secs(10), state_receiver.changed())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), change.wait_for_tip_change())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest.best_tip_hash(), Some(genesis.hash));

    let (rsp_tx, rsp_rx) = oneshot::channel();
    tx.send(NonFinalizedWriteMessage::Reconsider {
        hash: genesis.hash,
        rsp_tx,
    })
    .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), rsp_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        result,
        Err(ReconsiderError::MissingInvalidatedBlock(_))
    ));
    tokio::time::timeout(Duration::from_secs(10), state_receiver.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest.best_tip_hash(), Some(genesis.hash));
    assert!(state_receiver.borrow().is_chain_set_empty());

    join_write_worker(sender, worker).await;
}

/// Blocks evicted by the fork limit are reported like rejected blocks, so the state service can
/// download and commit them again if the network extends them (#11133).
#[test]
fn evicted_blocks_are_reported_as_rejected() {
    let _init_guard = zebra_test::init();
    let (mut state, finalized, root, _child) = populated_state();
    let received = std::time::Instant::now();

    let max_forks = u8::try_from(crate::constants::MAX_NON_FINALIZED_CHAIN_FORKS)
        .expect("the fork limit fits in a u8");
    for i in 1..=max_forks {
        let mut prepared = root
            .make_fake_child()
            .set_work(10)
            .set_block_commitment([i; 32])
            .prepare();
        prepared.received_time = Some(received + Duration::from_secs(i.into()));
        state.commit_block(prepared, &finalized).unwrap();
    }

    let (rejected_sender, mut rejected_receiver) = tokio::sync::mpsc::unbounded_channel();
    forget_evicted_blocks(&mut state, &rejected_sender);

    let NonFinalizedWriteOutcome::Rejected(evicted) = rejected_receiver
        .try_recv()
        .expect("one fork was evicted at the fork limit")
    else {
        panic!("evicted blocks are reported as rejected");
    };
    assert!(!state.any_chain_contains(&evicted));
    assert!(
        rejected_receiver.try_recv().is_err(),
        "blocks that are still in another chain are not reported",
    );

    forget_evicted_blocks(&mut state, &rejected_sender);
    assert!(
        rejected_receiver.try_recv().is_err(),
        "blocks are reported once"
    );
}

/// Finalizing re-inserts the remaining chains under the fork limits, so it can evict forks. Those
/// blocks are reported like rejected blocks, and the non-finalized state without them is
/// published, before the next block is committed.
#[test]
fn forks_evicted_by_finalizing_are_reported_and_published() {
    let _init_guard = zebra_test::init();
    let (mut finalized, mut state, genesis) = new_state_with_mainnet_genesis();
    finalized.set_finalized_value_pool(ValueBalance::<NonNegative>::fake_populated_pool());

    let mut best = vec![genesis.block.make_fake_child().set_work(10)];
    state
        .commit_new_chain(best[0].clone().prepare(), &finalized.db)
        .unwrap();
    let min_blocks = usize::try_from(crate::constants::MIN_NON_FINALIZED_BLOCKS_OVER_INDEX_LIMIT)
        .expect("the minimum fits in a usize");
    while best.len() < min_blocks + 2 {
        let tip = best.last().unwrap().make_fake_child().set_work(10);
        state
            .commit_block(tip.clone().prepare(), &finalized.db)
            .unwrap();
        best.push(tip);
    }
    let forks: Vec<_> = [1, 2]
        .map(|i| best[2].make_fake_child().set_block_commitment([i; 32]))
        .into_iter()
        .collect();
    for fork in &forks {
        state
            .commit_block(fork.clone().prepare(), &finalized.db)
            .unwrap();
    }
    assert_eq!(state.chain_count(), 3);
    assert!(state.take_evicted_block_hashes().is_empty());

    state.set_max_index_entries(Some(1));
    let (mut tip_sender, _latest, _change) = ChainTipSender::new(None, &Network::Mainnet);
    let (state_sender, state_receiver) = watch::channel(state.clone());
    let (rejected_sender, mut rejected_receiver) = tokio::sync::mpsc::unbounded_channel();

    finalize_root_blocks_and_forget_evicted(
        &mut finalized,
        &mut state,
        &mut None,
        &rejected_sender,
        &mut tip_sender,
        &state_sender,
        None,
    );

    assert!(finalized.db.finalized_tip_height() > Some(Height(0)));
    let NonFinalizedWriteOutcome::Rejected(evicted) = rejected_receiver
        .try_recv()
        .expect("finalizing evicted one fork")
    else {
        panic!("evicted blocks are reported as rejected");
    };
    assert!(forks.iter().any(|fork| fork.hash() == evicted));
    assert!(!state.any_chain_contains(&evicted));
    assert!(rejected_receiver.try_recv().is_err());

    assert!(state_receiver.has_changed().unwrap());
    assert!(!state_receiver.borrow().any_chain_contains(&evicted));
}

/// Finalizing re-inserts side chains one at a time, so a fork can be evicted before a later
/// fork that shares its side-branch ancestor is back. That ancestor must not be reported.
#[test]
fn finalizing_does_not_report_ancestors_of_retained_forks() {
    let _init_guard = zebra_test::init();
    let (mut finalized, mut state, genesis) = new_state_with_mainnet_genesis();
    finalized.set_finalized_value_pool(ValueBalance::<NonNegative>::fake_populated_pool());

    let mut best = vec![genesis.block.make_fake_child().set_work(10)];
    state
        .commit_new_chain(best[0].clone().prepare(), &finalized.db)
        .unwrap();
    let min_blocks = usize::try_from(crate::constants::MIN_NON_FINALIZED_BLOCKS_OVER_INDEX_LIMIT)
        .expect("the minimum fits in a usize");
    while best.len() < min_blocks + 2 {
        let tip = best.last().unwrap().make_fake_child().set_work(10);
        state
            .commit_block(tip.clone().prepare(), &finalized.db)
            .unwrap();
        best.push(tip);
    }

    // Side chains are re-inserted from the most work down: `high` first, then `middle`, which
    // evicts `high`, then `low`, which shares `shared` with `high` and evicts `middle`.
    let shared = best[2]
        .make_fake_child()
        .set_block_commitment([1; 32])
        .set_work(1);
    let high = shared
        .make_fake_child()
        .set_block_commitment([2; 32])
        .set_work(5);
    let low = shared
        .make_fake_child()
        .set_block_commitment([3; 32])
        .set_work(1);
    let middle = best[2]
        .make_fake_child()
        .set_block_commitment([4; 32])
        .set_work(3);
    for block in [&shared, &high, &low, &middle] {
        state
            .commit_block(block.clone().prepare(), &finalized.db)
            .unwrap();
    }
    assert_eq!(state.chain_count(), 4);
    assert!(state.take_evicted_block_hashes().is_empty());

    state.set_max_index_entries(Some(1));
    let (mut tip_sender, _latest, _change) = ChainTipSender::new(None, &Network::Mainnet);
    let (state_sender, _state_receiver) = watch::channel(state.clone());
    let (rejected_sender, mut rejected_receiver) = tokio::sync::mpsc::unbounded_channel();

    finalize_root_blocks_and_forget_evicted(
        &mut finalized,
        &mut state,
        &mut None,
        &rejected_sender,
        &mut tip_sender,
        &state_sender,
        None,
    );

    assert!(state.any_chain_contains(&shared.hash()));
    assert!(state.any_chain_contains(&low.hash()));
    let mut rejected = std::collections::HashSet::new();
    while let Ok(outcome) = rejected_receiver.try_recv() {
        let NonFinalizedWriteOutcome::Rejected(hash) = outcome else {
            panic!("evicted blocks are reported as rejected");
        };
        assert!(rejected.insert(hash), "each evicted block is reported once");
    }
    assert_eq!(rejected, [high.hash(), middle.hash()].into());
}

/// The block write task computes early mining work on a block that extends the best tip, and
/// then commits that block.
#[tokio::test]
async fn write_worker_computes_work_for_a_mining_candidate() {
    let _init_guard = zebra_test::init();

    let (finalized, state, _genesis) = new_state_with_mainnet_genesis();
    let [mut block1, block2]: [Block; 2] = [
        &zebra_test::vectors::BLOCK_MAINNET_1_BYTES[..],
        &zebra_test::vectors::BLOCK_MAINNET_2_BYTES[..],
    ]
    .map(|bytes| bytes.zcash_deserialize_into().expect("block is valid"));

    // Mainnet block 1 was mined hours after the genesis block, which the contextual time rule
    // doesn't allow. The state doesn't check proof of work, so the header can be changed.
    let context =
        read::difficulty::get_block_template_chain_info(&state, &finalized.db, &Network::Mainnet)
            .expect("a state with a genesis block has a context for the next block");
    let header = Arc::make_mut(&mut block1.header);
    header.time = context.min_time.into();
    header.difficulty_threshold = context.expected_difficulty;
    let (block1, block2) = (Arc::new(block1), Arc::new(block2));

    let (tip_sender, latest, _change) = ChainTipSender::new(None, &Network::Mainnet);
    let (state_sender, _state_receiver) = watch::channel(state.clone());
    let (sender, _resets, _rejections, worker) =
        BlockWriteSender::spawn(finalized, state, tip_sender, state_sender, false, None);
    let tx = sender.non_finalized.as_ref().unwrap();

    let mining_candidate = |block: Arc<Block>| async {
        let (rsp_tx, rsp_rx) = oneshot::channel();
        tx.send(NonFinalizedWriteMessage::MiningCandidate { block, rsp_tx })
            .unwrap();

        tokio::time::timeout(Duration::from_secs(10), rsp_rx)
            .await
            .expect("the write task answers")
            .expect("the write task is running")
    };

    // A block that doesn't extend the best tip doesn't get any work.
    assert_eq!(mining_candidate(block2).await, None);

    let chain_info = mining_candidate(block1.clone())
        .await
        .expect("a block that extends the best tip gets work");
    assert_eq!(chain_info.tip_hash, block1.hash());
    assert_eq!(chain_info.tip_height, Height(1));

    // The commit of the same block reuses the candidate's note commitment trees. It only does
    // that for the block allocation the candidate was computed from, so this fails if the two
    // messages stop sharing it.
    let reused_trees = || REUSED_TREES.load(Ordering::SeqCst);
    let reused_trees_before = reused_trees();

    let (rsp_tx, rsp_rx) = oneshot::channel();
    tx.send(NonFinalizedWriteMessage::Commit((
        block1.clone().prepare(),
        rsp_tx,
        None,
    )))
    .unwrap();
    let committed = tokio::time::timeout(Duration::from_secs(10), rsp_rx)
        .await
        .expect("the write task answers")
        .expect("the write task is running");
    assert_eq!(committed.ok(), Some(block1.hash()));
    assert_eq!(latest.best_tip_hash(), Some(block1.hash()));
    assert!(
        reused_trees() > reused_trees_before,
        "the commit reuses the trees that were computed for the candidate"
    );

    join_write_worker(sender, worker).await;
}

/// A block that was validated as a proposal is committed by rebinding the chain its validation
/// built, and any other block is committed as usual.
#[tokio::test]
async fn write_worker_rebinds_a_solved_proposal() {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let (finalized, state, _genesis) = new_state_with_mainnet_genesis();
    let [block1, block2]: [Block; 2] = [
        &zebra_test::vectors::BLOCK_MAINNET_1_BYTES[..],
        &zebra_test::vectors::BLOCK_MAINNET_2_BYTES[..],
    ]
    .map(|bytes| bytes.zcash_deserialize_into().expect("block is valid"));

    let (tip_sender, latest, _change) = ChainTipSender::new(None, &network);
    let (state_sender, state_receiver) = watch::channel(state.clone());
    let db = finalized.db.clone();
    let (sender, _resets, _rejections, worker) =
        BlockWriteSender::spawn(finalized, state, tip_sender, state_sender, false, None);
    let tx = sender.non_finalized.as_ref().unwrap();

    // Gives `block` a header that is contextually valid on the best tip, as a block template has.
    let on_best_tip = |mut block: Block| {
        let snapshot = state_receiver.borrow().clone();
        let context = read::difficulty::get_block_template_chain_info(&snapshot, &db, &network)
            .expect("the state has a context for the next block");
        let header = Arc::make_mut(&mut block.header);
        header.previous_block_hash = context.tip_hash;
        header.time = context.min_time.into();
        header.difficulty_threshold = context.expected_difficulty;
        Arc::new(block)
    };
    let commit = |block: SemanticallyVerifiedBlock,
                  contextual: Option<Box<ContextuallyVerifiedBlock>>| async {
        let (rsp_tx, rsp_rx) = oneshot::channel();
        tx.send(NonFinalizedWriteMessage::Commit((
            block, rsp_tx, contextual,
        )))
        .unwrap();

        tokio::time::timeout(Duration::from_secs(10), rsp_rx)
            .await
            .expect("the write task answers")
            .expect("the write task is running")
    };

    // The proposal's parent has to be in the non-finalized state for its chain to be rebound.
    let block1 = on_best_tip(block1);
    assert_eq!(
        commit(block1.clone().prepare(), None).await.ok(),
        Some(block1.hash())
    );

    // Validate a proposal on a snapshot of the state, like the read state service does.
    let proposal = on_best_tip(block2);
    let mut snapshot = state_receiver.borrow().clone();
    let mut expected = snapshot.clone();
    validate_and_commit_non_finalized(&db, &mut snapshot, proposal.clone().prepare())
        .expect("the proposal is contextually valid");
    let prepared_chain = snapshot
        .remove_chain_with_tip(proposal.hash())
        .expect("validation adds the proposal to a chain");
    let contextual = prepared_chain
        .tip_block()
        .expect("the proposal is the chain's tip")
        .clone();
    snapshot.store_prepared_chain(prepared_chain);
    assert!(snapshot.has_prepared_chain());

    // A solved proposal only differs in its nonce and solution.
    let mut solved = (*proposal).clone();
    Arc::make_mut(&mut solved.header).nonce = [0xff; 32].into();
    let solved = Arc::new(solved);
    assert_ne!(solved.hash(), proposal.hash());

    let received_time = std::time::Instant::now();
    let mut rebound = contextual.clone();
    rebound.rebind(solved.clone(), received_time);
    let semantic = solved.clone().prepare();

    let committed = commit(semantic, Some(Box::new(rebound))).await;
    assert_eq!(committed.ok(), Some(solved.hash()));
    assert_eq!(latest.best_tip_hash(), Some(solved.hash()));
    assert!(
        !snapshot.has_prepared_chain(),
        "the commit rebinds the prepared chain instead of pushing the block",
    );

    // The rebound chain is the same as a chain that the solved block was pushed onto.
    let mut pushed = solved.clone().prepare();
    pushed.received_time = Some(received_time);
    validate_and_commit_non_finalized(&db, &mut expected, pushed)
        .expect("the solved block is contextually valid");
    let best_chain = state_receiver
        .borrow()
        .best_chain()
        .expect("the state has a best chain")
        .clone();
    assert!(
        best_chain.eq_internal_state(expected.best_chain().expect("the state has a best chain")),
        "rebinding gives the same chain as pushing the solved block",
    );

    join_write_worker(sender, worker).await;
}

/// The block write task drops a prepared chain once the best chain is longer than it, and keeps
/// it while a block that solves its proposal could still extend the best chain.
#[tokio::test]
async fn write_worker_drops_a_prepared_chain_that_the_best_chain_passed() {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let (finalized, state, _genesis) = new_state_with_mainnet_genesis();
    let [block1, block2, block3]: [Block; 3] = [
        &zebra_test::vectors::BLOCK_MAINNET_1_BYTES[..],
        &zebra_test::vectors::BLOCK_MAINNET_2_BYTES[..],
        &zebra_test::vectors::BLOCK_MAINNET_3_BYTES[..],
    ]
    .map(|bytes| bytes.zcash_deserialize_into().expect("block is valid"));

    let (tip_sender, latest, _change) = ChainTipSender::new(None, &network);
    let (state_sender, state_receiver) = watch::channel(state.clone());
    let db = finalized.db.clone();
    let (sender, _resets, _rejections, worker) =
        BlockWriteSender::spawn(finalized, state, tip_sender, state_sender, false, None);
    let tx = sender.non_finalized.as_ref().unwrap();

    // Gives `block` a header that is contextually valid on the best tip, as a block template has.
    let on_best_tip = |mut block: Block| {
        let snapshot = state_receiver.borrow().clone();
        let context = read::difficulty::get_block_template_chain_info(&snapshot, &db, &network)
            .expect("the state has a context for the next block");
        let header = Arc::make_mut(&mut block.header);
        header.previous_block_hash = context.tip_hash;
        header.time = context.min_time.into();
        header.difficulty_threshold = context.expected_difficulty;
        Arc::new(block)
    };
    let commit = |block: Arc<Block>| async {
        let hash = block.hash();
        let (rsp_tx, rsp_rx) = oneshot::channel();
        tx.send(NonFinalizedWriteMessage::Commit((
            block.prepare(),
            rsp_tx,
            None,
        )))
        .unwrap();

        let committed = tokio::time::timeout(Duration::from_secs(10), rsp_rx)
            .await
            .expect("the write task answers")
            .expect("the write task is running");
        assert_eq!(committed.ok(), Some(hash));
    };
    // The write task drops a passed prepared chain after it answers the commit. It handles one
    // request at a time, so it has finished with that commit once it answers another request.
    let after_last_commit = || async {
        let (rsp_tx, rsp_rx) = oneshot::channel();
        tx.send(NonFinalizedWriteMessage::Invalidate {
            hash: block::Hash([0xff; 32]),
            rsp_tx,
        })
        .unwrap();

        let invalidated = tokio::time::timeout(Duration::from_secs(10), rsp_rx)
            .await
            .expect("the write task answers")
            .expect("the write task is running");
        assert!(invalidated.is_err(), "no block has this hash");
    };

    commit(on_best_tip(block1)).await;

    // Validate a proposal on a snapshot of the state, like the read state service does.
    let proposal = on_best_tip(block2);
    let mut snapshot = state_receiver.borrow().clone();
    validate_and_commit_non_finalized(&db, &mut snapshot, proposal.clone().prepare())
        .expect("the proposal is contextually valid");
    let prepared_chain = snapshot
        .remove_chain_with_tip(proposal.hash())
        .expect("validation adds the proposal to a chain");
    snapshot.store_prepared_chain(prepared_chain);

    // Another block at the proposal's height leaves the prepared chain as long as the best chain.
    let mut sibling = (*proposal).clone();
    Arc::make_mut(&mut sibling.header).nonce = [0xff; 32].into();
    let sibling = Arc::new(sibling);
    commit(sibling.clone()).await;
    after_last_commit().await;
    assert_eq!(latest.best_tip_hash(), Some(sibling.hash()));
    assert!(snapshot.has_prepared_chain());

    // A block above the proposal's height makes the best chain longer.
    commit(on_best_tip(block3)).await;
    after_last_commit().await;
    assert!(
        !snapshot.has_prepared_chain(),
        "a proposal below the best tip can't extend the best chain",
    );

    join_write_worker(sender, worker).await;
}

#[tokio::test]
async fn write_worker_publishes_state_before_invalidate_and_reconsider_reply() {
    let _init_guard = zebra_test::init();
    let (state, finalized, root, child) = populated_state();
    let (tip_sender, latest, _change) = ChainTipSender::new(None, &Network::Mainnet);
    let (state_sender, state_receiver) = watch::channel(state.clone());
    let (sender, _resets, _rejections, worker) =
        BlockWriteSender::spawn(finalized, state, tip_sender, state_sender, false, None);
    let tx = sender.non_finalized.as_ref().unwrap();

    // Repeat invalidate and reconsider in a tight loop to catch replies sent before
    // `update_latest_chain_channels` updates the watch channels.
    for round in 0..50 {
        let (rsp_tx, rsp_rx) = oneshot::channel();
        tx.send(NonFinalizedWriteMessage::Invalidate {
            hash: child.hash(),
            rsp_tx,
        })
        .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(10), rsp_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.unwrap(), child.hash());
        assert_eq!(
            state_receiver.borrow().best_tip().map(|(_, hash)| hash),
            Some(root.hash()),
            "round {round}: read state snapshot must reflect invalidation before reply"
        );
        assert_eq!(
            latest.best_tip_hash(),
            Some(root.hash()),
            "round {round}: latest chain tip must reflect invalidation before reply"
        );

        let (rsp_tx, rsp_rx) = oneshot::channel();
        tx.send(NonFinalizedWriteMessage::Reconsider {
            hash: child.hash(),
            rsp_tx,
        })
        .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(10), rsp_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.unwrap(), vec![child.hash()]);
        assert_eq!(
            state_receiver.borrow().best_tip().map(|(_, hash)| hash),
            Some(child.hash()),
            "round {round}: read state snapshot must reflect reconsideration before reply"
        );
        assert_eq!(
            latest.best_tip_hash(),
            Some(child.hash()),
            "round {round}: latest chain tip must reflect reconsideration before reply"
        );
    }

    join_write_worker(sender, worker).await;
}

/// A copy of a block can reach the block write task just after that block was reconsidered. The
/// copy is refused, but the state still has the block: it is not reported as rejected, and a
/// block above it commits.
#[tokio::test]
async fn refused_copy_of_a_reconsidered_block_leaves_the_block_in_the_state() {
    use zebra_chain::{
        transaction::{self, LockTime, Transaction},
        transparent,
    };

    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let (finalized, state, _genesis) = new_state_with_mainnet_genesis();
    let [block1, block2, block3]: [Block; 3] = [
        &zebra_test::vectors::BLOCK_MAINNET_1_BYTES[..],
        &zebra_test::vectors::BLOCK_MAINNET_2_BYTES[..],
        &zebra_test::vectors::BLOCK_MAINNET_3_BYTES[..],
    ]
    .map(|bytes| bytes.zcash_deserialize_into().expect("block is valid"));

    let (tip_sender, _latest, _change) = ChainTipSender::new(None, &network);
    let (state_sender, state_receiver) = watch::channel(state.clone());
    let db = finalized.db.clone();
    let (sender, _resets, mut outcomes, worker) =
        BlockWriteSender::spawn(finalized, state, tip_sender, state_sender, false, None);
    let tx = sender.non_finalized.as_ref().unwrap();

    // Gives `block` a header that is contextually valid on the best tip, as a block template has.
    let on_best_tip = |mut block: Block| {
        let snapshot = state_receiver.borrow().clone();
        let context = read::difficulty::get_block_template_chain_info(&snapshot, &db, &network)
            .expect("the state has a context for the next block");
        let header = Arc::make_mut(&mut block.header);
        header.previous_block_hash = context.tip_hash;
        header.time = context.min_time.into();
        header.difficulty_threshold = context.expected_difficulty;
        Arc::new(block)
    };
    let send = |block: Arc<Block>| {
        let (rsp_tx, rsp_rx) = oneshot::channel();
        tx.send(NonFinalizedWriteMessage::Commit((
            block.prepare(),
            rsp_tx,
            None,
        )))
        .unwrap();
        async {
            tokio::time::timeout(Duration::from_secs(10), rsp_rx)
                .await
                .expect("the write task answers")
                .expect("the write task is running")
        }
    };

    let block1 = on_best_tip(block1);
    assert_eq!(send(block1.clone()).await.ok(), Some(block1.hash()));
    let block2 = on_best_tip(block2);
    assert_eq!(send(block2.clone()).await.ok(), Some(block2.hash()));
    let block3 = on_best_tip(block3);

    // The copy has the block's header, and spends an output that doesn't exist.
    let mut copy = (*block2).clone();
    copy.transactions.push(Arc::new(Transaction::test_v4(
        vec![transparent::Input::PrevOut {
            outpoint: transparent::OutPoint::from_usize(transaction::Hash([0xab; 32]), 0),
            unlock_script: transparent::Script::new(&[]),
            sequence: 0,
        }],
        Vec::new(),
        LockTime::min_lock_time_timestamp(),
        Height(0),
    )));
    assert_eq!(copy.hash(), block2.hash());

    let (rsp_tx, invalidated) = oneshot::channel();
    tx.send(NonFinalizedWriteMessage::Invalidate {
        hash: block2.hash(),
        rsp_tx,
    })
    .unwrap();
    // The task takes these in order, so the copy is checked after the block is back.
    let (rsp_tx, reconsidered) = oneshot::channel();
    tx.send(NonFinalizedWriteMessage::Reconsider {
        hash: block2.hash(),
        rsp_tx,
    })
    .unwrap();
    let copy_committed = send(Arc::new(copy));
    let block3_committed = send(block3.clone());

    assert_eq!(invalidated.await.unwrap().ok(), Some(block2.hash()));
    assert_eq!(reconsidered.await.unwrap().ok(), Some(vec![block2.hash()]));
    let copy_committed = copy_committed.await;
    assert!(copy_committed.is_err(), "{copy_committed:?}");
    assert_eq!(
        block3_committed.await.ok(),
        Some(block3.hash()),
        "a block above the reconsidered block commits"
    );

    let mut reported = Vec::new();
    while let Ok(outcome) = outcomes.try_recv() {
        reported.push(outcome);
    }
    // The block is reported as rejected when it is invalidated, and never after it is back.
    let back = reported
        .iter()
        .position(|outcome| {
            matches!(outcome, NonFinalizedWriteOutcome::Reconsidered(hash, _) if *hash == block2.hash())
        })
        .expect("the reconsidered block is reported");
    assert!(
        !reported[back..].contains(&NonFinalizedWriteOutcome::Rejected(block2.hash())),
        "{reported:?}"
    );

    join_write_worker(sender, worker).await;
}

#[test]
fn precious_response_follows_tip_and_snapshot_publication() {
    use std::{
        future::Future,
        pin::Pin,
        sync::atomic::{AtomicBool, Ordering},
        task::{Context, Wake, Waker},
    };

    struct AtResponse {
        tip: LatestChainTip,
        snapshot: watch::Receiver<NonFinalizedState>,
        expected: block::Hash,
        published: AtomicBool,
    }

    impl Wake for AtResponse {
        fn wake(self: Arc<Self>) {
            // Observe the exact send boundary without racing a separate receiver task.
            self.published.store(
                self.tip.best_tip_hash() == Some(self.expected)
                    && self.snapshot.borrow().best_tip().map(|(_, hash)| hash)
                        == Some(self.expected),
                Ordering::SeqCst,
            );
        }
    }

    let _init_guard = zebra_test::init();
    let (mut state, finalized, root, first) = populated_state();
    let second = root
        .make_fake_child()
        .set_work(10)
        .set_block_commitment([1; 32]);
    let mut prepared = second.clone().prepare();
    prepared.received_time = Some(std::time::Instant::now());
    state.commit_block(prepared, &finalized.db).unwrap();
    assert_eq!(state.best_tip().unwrap().1, first.hash());
    let (mut chain_tip_sender, tip, _) = ChainTipSender::new(None, &Network::Mainnet);
    let (non_finalized_state_sender, snapshot) = watch::channel(state.clone());
    update_latest_chain_channels(
        &state,
        &finalized.db,
        &mut chain_tip_sender,
        &non_finalized_state_sender,
        None,
    );
    let observation = Arc::new(AtResponse {
        tip: tip.clone(),
        snapshot,
        expected: second.hash(),
        published: AtomicBool::new(false),
    });
    let waker = Waker::from(observation.clone());
    let mut cx = Context::from_waker(&waker);
    let (rsp_tx, mut rsp_rx) = oneshot::channel();
    assert!(Pin::new(&mut rsp_rx).poll(&mut cx).is_pending());
    let (queued, non_finalized_block_write_receiver) = tokio::sync::mpsc::unbounded_channel();
    queued
        .send(NonFinalizedWriteMessage::Precious {
            hash: second.hash(),
            rsp_tx,
        })
        .unwrap();
    drop(queued);
    let (invalid_block_reset_sender, _resets) = tokio::sync::mpsc::unbounded_channel();
    // Bind the worker first: temporaries in a single `.run()` statement, such as the unused
    // finalized-block sender, would live until `run()` returns and keep its first loop waiting.
    let worker = WriteBlockWorkerTask {
        finalized_block_write_receiver: tokio::sync::mpsc::unbounded_channel().1,
        non_finalized_block_write_receiver,
        finalized_state: finalized,
        non_finalized_state: state,
        invalid_block_reset_sender,
        non_finalized_rejected_sender: tokio::sync::mpsc::unbounded_channel().0,
        chain_tip_sender,
        non_finalized_state_sender,
        backup_dir_path: None,
    };
    worker.run();
    assert_eq!(rsp_rx.try_recv().unwrap().unwrap(), second.hash());
    assert!(
        observation.published.load(Ordering::SeqCst),
        "the selected tip and read-state snapshot must be published before the response",
    );
}

/// A `preciousblock` call that keeps the best tip doesn't publish the state again, and a call
/// whose caller has stopped waiting isn't applied.
#[tokio::test]
async fn precious_call_that_keeps_the_best_tip_does_not_publish() {
    let _init_guard = zebra_test::init();
    let (mut state, finalized, root, first) = populated_state();
    let second = root
        .make_fake_child()
        .set_work(10)
        .set_block_commitment([1; 32]);
    let second_hash = second.hash();
    let mut prepared = second.prepare();
    prepared.received_time = Some(std::time::Instant::now());
    state.commit_block(prepared, &finalized.db).unwrap();
    assert_eq!(state.best_tip().unwrap().1, first.hash());

    let (tip_sender, _latest, _change) = ChainTipSender::new(None, &Network::Mainnet);
    let (state_sender, snapshot) = watch::channel(state.clone());
    let (sender, _resets, _rejections, worker) =
        BlockWriteSender::spawn(finalized, state, tip_sender, state_sender, false, None);
    let tx = sender.non_finalized.as_ref().unwrap();

    // A call that would switch the best tip, from a caller that has timed out.
    let (rsp_tx, abandoned_rsp_rx) = oneshot::channel();
    drop(abandoned_rsp_rx);
    tx.send(NonFinalizedWriteMessage::Precious {
        hash: second_hash,
        rsp_tx,
    })
    .unwrap();

    // The best tip, then a block the state doesn't have.
    for hash in [first.hash(), block::Hash([0; 32])] {
        let (rsp_tx, rsp_rx) = oneshot::channel();
        tx.send(NonFinalizedWriteMessage::Precious { hash, rsp_tx })
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(10), rsp_rx)
            .await
            .expect("the write task answers")
            .expect("the write task is running");
    }
    assert!(
        !snapshot.has_changed().unwrap(),
        "an abandoned call, and a call that keeps the best tip, must not publish the state",
    );

    join_write_worker(sender, worker).await;
}
