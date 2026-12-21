//! Tests for invalidated and reconsidered blocks.

use super::*;

fn mainnet_blocks() -> Vec<Arc<Block>> {
    Network::Mainnet
        .blockchain_map()
        .range(0..=10)
        .map(|(_height, bytes)| bytes.zcash_deserialize_into().map(Arc::new).unwrap())
        .collect()
}

/// A state whose last checkpoint is block 6, with block 7 in the non-finalized state.
fn start(runtime: &Runtime, blocks: &[Arc<Block>]) -> StateService {
    let (mut state, _, _, _) = runtime.block_on(StateService::new(
        Config::ephemeral(),
        &Network::Mainnet,
        Height(6),
        0,
    ));
    for block in &blocks[..=6] {
        state
            .queue_and_commit_to_finalized_state(CheckpointVerifiedBlock::from(block.clone()))
            .blocking_recv()
            .unwrap()
            .unwrap();
    }
    commit(runtime, &mut state, &blocks[7]).unwrap();
    state
}

type CommitResult = std::result::Result<block::Hash, crate::CommitSemanticallyVerifiedError>;

fn answer(
    runtime: &Runtime,
    rx: tokio::sync::oneshot::Receiver<CommitResult>,
) -> Option<CommitResult> {
    runtime
        .block_on(async { tokio::time::timeout(Duration::from_secs(5), rx).await })
        .ok()
        .map(|rsp| rsp.expect("not dropped"))
}

fn commit(runtime: &Runtime, state: &mut StateService, block: &Arc<Block>) -> CommitResult {
    let rx = state.queue_and_commit_to_non_finalized_state(block.clone().prepare(), None);
    answer(runtime, rx).expect("the block is answered within 5 seconds")
}

fn call(runtime: &Runtime, state: &mut StateService, request: Request) -> Response {
    runtime
        .block_on(async { state.ready().await?.call(request).await })
        .expect("the state answers")
}

fn known(
    runtime: &Runtime,
    state: &mut StateService,
    hash: block::Hash,
) -> Option<crate::KnownBlock> {
    match call(runtime, state, Request::KnownBlock(hash)) {
        Response::KnownBlock(location) => location,
        _ => unreachable!(),
    }
}

/// A sibling of `block` with another hash, which is also contextually valid.
fn sibling(block: &Arc<Block>) -> Arc<Block> {
    let mut block = Block::clone(block);
    Arc::make_mut(&mut block.header).nonce.0[0] ^= 1;
    Arc::new(block)
}

/// Block 9 arrives while its parent 8 is invalidated, and commits once 8 is reconsidered.
#[test]
fn a_child_that_arrived_while_its_parent_was_invalidated_commits() {
    let _init_guard = zebra_test::init();
    let runtime = Runtime::new().unwrap();
    let blocks = mainnet_blocks();
    let mut state = start(&runtime, &blocks);
    commit(&runtime, &mut state, &blocks[8]).unwrap();
    call(
        &runtime,
        &mut state,
        Request::InvalidateBlock(blocks[8].hash()),
    );

    // The state forgets block 8 when it answers this request, so block 9 is queued.
    assert_eq!(known(&runtime, &mut state, blocks[8].hash()), None);
    let child = state.queue_and_commit_to_non_finalized_state(blocks[9].clone().prepare(), None);
    assert_eq!(
        known(&runtime, &mut state, blocks[9].hash()),
        Some(crate::KnownBlock::Queue)
    );

    call(
        &runtime,
        &mut state,
        Request::ReconsiderBlock(blocks[8].hash()),
    );
    // Any request sends the queued child.
    known(&runtime, &mut state, blocks[8].hash());
    assert!(matches!(answer(&runtime, child), Some(Ok(_))));
}

/// Two blocks at the same height are invalidated. Both stay invalidated, and both can be
/// reconsidered.
#[test]
fn two_blocks_at_one_height_stay_invalidated() {
    let _init_guard = zebra_test::init();
    let runtime = Runtime::new().unwrap();
    let blocks = mainnet_blocks();
    let mut state = start(&runtime, &blocks);
    let siblings = [blocks[8].clone(), sibling(&blocks[8])];
    for block in &siblings {
        commit(&runtime, &mut state, block).unwrap();
    }
    for block in &siblings {
        call(&runtime, &mut state, Request::InvalidateBlock(block.hash()));
    }

    for block in &siblings {
        let again = commit(&runtime, &mut state, block);
        assert!(again.is_err(), "an invalidated block committed again");
    }
    for block in &siblings {
        call(&runtime, &mut state, Request::ReconsiderBlock(block.hash()));
    }
}

/// Invalidating 8 drops both 9a and 9b. Neither may stay known as sent.
#[test]
fn every_fork_dropped_by_an_invalidation_is_forgotten() {
    let _init_guard = zebra_test::init();
    let runtime = Runtime::new().unwrap();
    let blocks = mainnet_blocks();
    let mut state = start(&runtime, &blocks);
    let (a, b) = (blocks[9].clone(), sibling(&blocks[9]));
    for block in [&blocks[8], &a, &b] {
        commit(&runtime, &mut state, block).unwrap();
    }
    call(
        &runtime,
        &mut state,
        Request::InvalidateBlock(blocks[8].hash()),
    );
    let after_invalidate = [&a, &b].map(|block| known(&runtime, &mut state, block.hash()));

    call(
        &runtime,
        &mut state,
        Request::ReconsiderBlock(blocks[8].hash()),
    );
    // Any request handles the write task's answers.
    known(&runtime, &mut state, blocks[8].hash());
    let in_chain = {
        let non_finalized = state.read_service.latest_non_finalized_state();
        [&a, &b].map(|block| non_finalized.any_chain_contains(&block.hash()))
    };
    // At most one of the forks is restored. The other one must be accepted when it arrives again.
    for (block, in_chain) in [&a, &b].into_iter().zip(in_chain) {
        if !in_chain {
            let again = commit(&runtime, &mut state, block);
            assert!(again.is_ok(), "a block in no chain is refused: {again:?}");
        }
    }
    assert_eq!(after_invalidate, [None, None]);
}

/// A request that waits for an output of 8 is answered when 8 is reconsidered.
#[test]
fn a_waiting_utxo_request_is_answered_by_a_reconsidered_block() {
    let _init_guard = zebra_test::init();
    let runtime = Runtime::new().unwrap();
    let blocks = mainnet_blocks();
    let mut state = start(&runtime, &blocks);
    commit(&runtime, &mut state, &blocks[8]).unwrap();
    call(
        &runtime,
        &mut state,
        Request::InvalidateBlock(blocks[8].hash()),
    );

    let outpoint = transparent::OutPoint {
        hash: blocks[8].transactions[0].hash(),
        index: 0,
    };
    let request = runtime
        .block_on(state.ready())
        .unwrap()
        .call(Request::AwaitUtxo(outpoint));
    let waiting = runtime.spawn(request);
    std::thread::sleep(Duration::from_millis(500));
    assert!(!waiting.is_finished(), "the output is gone with block 8");

    call(
        &runtime,
        &mut state,
        Request::ReconsiderBlock(blocks[8].hash()),
    );
    for _ in 0..5 {
        call(&runtime, &mut state, Request::KnownBlock(blocks[8].hash()));
    }
    let new_request = runtime.block_on(async {
        let rsp = state
            .ready()
            .await
            .unwrap()
            .call(Request::AwaitUtxo(outpoint));
        tokio::time::timeout(Duration::from_secs(5), rsp)
            .await
            .is_ok()
    });
    assert!(new_request, "a new request finds the output");
    let old_request = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .is_ok()
    });
    assert!(old_request, "the waiting request is still waiting");
}

/// A body with the same hash as a reconsidered block, but other authorizing data, is refused. The
/// reconsidered block stays known, and its child commits.
#[test]
fn a_forged_copy_behind_a_reconsider_does_not_lock_out_the_block() -> Result<()> {
    use zebra_chain::{
        block::ChainHistoryBlockTxAuthCommitmentHash,
        primitives::zcash_history::BlockCommitmentTreeRoots, serialization::BytesInDisplayOrder,
    };

    let _init_guard = zebra_test::init();
    let ledger_strategy = nu5_ledger_strategy();

    proptest!(
        ProptestConfig::with_cases(1),
        |((chain, _count, network, _history_tree) in PreparedChain::default()
            .with_ledger_strategy(ledger_strategy)
            .with_valid_commitments()
            .no_shrink())| {
            let nu5_height = NetworkUpgrade::Nu5.activation_height(&network).unwrap();
            let parent_index = chain.iter().position(|block| block.height == nu5_height).unwrap();

            Runtime::new().unwrap().block_on(async {
                tokio::time::timeout(Duration::from_secs(30), async {
                    let (mut state, _, _, _) = StateService::new(
                        Config::ephemeral(),
                        &network,
                        chain[parent_index - 1].height,
                        0,
                    ).await;

                    for block in chain.iter().take(parent_index) {
                        state
                            .queue_and_commit_to_finalized_state(
                                CheckpointVerifiedBlock::from(block.block.clone()),
                            )
                            .await
                            .expect("write task responds")
                            .expect("valid prefix commits");
                    }

                    // Transparent-only coinbases avoid arbitrary shielded anchors. Zero-valued
                    // outputs leave the generated value pools and note commitment trees unchanged.
                    let trees = state.read_service.db.note_commitment_trees_for_tip();
                    let mut history_tree = state.read_service.db.history_tree();
                    let mut previous_hash = state.read_service.db.finalized_tip_hash();
                    let mut next_block = |template: &SemanticallyVerifiedBlock| {
                        let coinbase = transaction::Transaction::test_v5(
                            NetworkUpgrade::Nu5,
                            template.block.transactions[0].inputs(),
                            vec![transparent::Output {
                                value: 0.try_into().unwrap(),
                                lock_script: transparent::Script::new(&[]),
                            }],
                            transaction::LockTime::unlocked(),
                            template.height,
                        );
                        let mut block = Block::clone(&template.block);
                        block.transactions = vec![Arc::new(coinbase)];
                        let commitment = ChainHistoryBlockTxAuthCommitmentHash::from_commitments(
                            &history_tree.hash().expect("the prefix includes Heartwood"),
                            &block.auth_data_root(),
                        );
                        let header = Arc::make_mut(&mut block.header);
                        header.previous_block_hash = previous_hash;
                        header.merkle_root = block.transactions.iter().collect();
                        header.commitment_bytes = commitment.bytes_in_serialized_order().into();
                        let block = Arc::new(block);
                        Arc::make_mut(&mut history_tree).push(
                            &network,
                            block.clone(),
                            BlockCommitmentTreeRoots {
                                sapling: &trees.sapling.root(),
                                orchard: &trees.orchard.root(),
                                ironwood: &trees.ironwood.root(),
                            },
                        ).expect("transparent-only blocks extend the history tree");
                        previous_hash = block.hash();
                        block.prepare()
                    };
                    let parent = next_block(&chain[parent_index]);
                    let honest = next_block(&chain[parent_index + 1]);
                    let child = next_block(&chain[parent_index + 2]);
                    let forged = coinbase_authorization_twin(&honest.block);
                    assert_eq!(forged.hash(), honest.hash);
                    assert_eq!(forged.transactions[0].hash(), honest.block.transactions[0].hash());
                    assert_ne!(forged.auth_data_root(), honest.block.auth_data_root());

                    for block in [parent, honest.clone()] {
                        state
                            .queue_and_commit_to_non_finalized_state(block, None)
                            .await
                            .expect("write task responds")
                            .expect("valid block commits");
                    }
                    state
                        .ready().await.unwrap()
                        .call(Request::InvalidateBlock(honest.hash)).await.unwrap();

                    // Holding the watch channel stops the write task when it publishes the result
                    // of the first message, so the next two messages are in its channel together.
                    let receiver = state.read_service.non_finalized_state_receiver.clone();
                    let (reconsider_rx, forged_rx) = receiver.borrow_mapped(|_guard| {
                        drop(state.send_invalidate_block(block::Hash([0xab; 32])));
                        std::thread::sleep(Duration::from_millis(300));
                        let reconsider_rx = state.send_reconsider_block(honest.hash);
                        let forged_rx = state
                            .queue_and_commit_to_non_finalized_state(forged.prepare(), None);
                        (reconsider_rx, forged_rx)
                    });
                    reconsider_rx.await.unwrap().expect("block is reconsidered");
                    let forged_result = forged_rx.await.unwrap();
                    assert!(forged_result.is_err());

                    // Any request handles the write task's answers.
                    state
                        .ready().await.unwrap()
                        .call(Request::KnownBlock(honest.hash)).await.unwrap();
                    let is_sent = state.non_finalized_block_write_sent_hashes.contains(&honest.hash);
                    assert!(state.read_service.latest_non_finalized_state().any_chain_contains(&honest.hash));

                    let child_rx = state.queue_and_commit_to_non_finalized_state(child, None);
                    let child = tokio::time::timeout(Duration::from_secs(5), child_rx).await;
                    assert!(
                        matches!(child, Ok(Ok(Ok(_)))),
                        "a child of a block in the best chain can't commit: {child:?}, sent {is_sent}",
                    );
                })
                .await
                .expect("queued replacement completes before the timeout");
            });
        }
    );

    Ok(())
}
