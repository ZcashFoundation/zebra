//! StateService test vectors.

#![allow(clippy::unwrap_in_result)]

// TODO: move these tests into tests::vectors and tests::prop modules.

use std::{
    env,
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::runtime::Runtime;
use tower::{buffer::Buffer, util::BoxService, Service, ServiceExt as _};

use zebra_chain::{
    amount::DeferredPoolBalanceChange,
    block::{self, Block, CountedHeader, Height, SerializedBlock, MAX_BLOCK_BYTES},
    chain_tip::ChainTip,
    fmt::SummaryDebug,
    parameters::{
        testnet::{ConfiguredActivationHeights, ParametersBuilder},
        Network, NetworkUpgrade,
    },
    serialization::{ZcashDeserialize, ZcashDeserializeInto, ZcashSerialize},
    transaction, transparent,
    value_balance::ValueBalance,
    LedgerState,
};

use zebra_test::{prelude::*, transcript::Transcript};

use crate::{
    arbitrary::Prepare,
    init_test,
    service::{
        arbitrary::{populated_state, populated_state_with_debug, PreparedChain},
        chain_tip::TipAction,
        StateService,
    },
    tests::setup::{partial_nu5_chain_strategy, transaction_v4_from_coinbase},
    BoxError, CheckpointVerifiedBlock, CommitBlockError, Config, PreciousError, ReadRequest,
    Request, Response, SemanticallyVerifiedBlock, ValidateContextError,
};

mod invalidated;
mod prop;

const LAST_BLOCK_HEIGHT: u32 = 10;

#[tokio::test(flavor = "multi_thread")]
async fn state_propagates_incomplete_block_body_errors() {
    use crate::{BlockReadError, DiskWriteBatch, TransactionLocation, WriteDisk};

    let _init_guard = zebra_test::init();
    tokio::time::timeout(Duration::from_secs(30), async {
        let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
            .values()
            .take(2)
            .map(|bytes| bytes.zcash_deserialize_into().unwrap())
            .collect();
        let block = blocks.last().unwrap().clone();
        let height = block.coinbase_height().unwrap();
        let (state, read_state, _, _) =
            populated_state_with_debug(blocks, &Network::Mainnet, true).await;
        let db = read_state.db();
        let mut batch = DiskWriteBatch::new();
        batch.zs_delete_range(
            &db.cf_handle("tx_by_loc").unwrap(),
            TransactionLocation::min_for_height(height),
            TransactionLocation::min_for_height(height.next().unwrap()),
        );
        // Exercise the size fallback used before block-info backfilling has finished.
        batch.zs_delete(&db.cf_handle("block_info").unwrap(), height);
        db.write_batch(batch).unwrap();

        let expected = BlockReadError::BlockBodyUnavailable { height };
        for query in [height.into(), block.hash().into()] {
            for request in [
                ReadRequest::Block(query),
                ReadRequest::AnyChainBlock(query),
                ReadRequest::BlockAndSize(query),
                ReadRequest::RawBlock(query),
                ReadRequest::SpentOutputs(query),
                ReadRequest::TipBlockSize,
            ] {
                let error = read_state.clone().oneshot(request).await.unwrap_err();
                assert_eq!(error.downcast_ref::<BlockReadError>(), Some(&expected));
            }
            let error = state
                .clone()
                .oneshot(Request::Block(query))
                .await
                .unwrap_err();
            assert_eq!(error.downcast_ref::<BlockReadError>(), Some(&expected));
        }

        for tx in &block.transactions {
            let error = read_state
                .clone()
                .oneshot(ReadRequest::AnyChainRawTransaction(tx.hash()))
                .await
                .unwrap_err();
            assert_eq!(error.downcast_ref::<BlockReadError>(), Some(&expected));
        }

        let ancestors = super::block_iter::any_ancestor_blocks(
            &read_state.latest_non_finalized_state(),
            db,
            block.hash(),
        );
        let error =
            super::check::legacy_chain(Height(0), ancestors, &Network::Mainnet, 10).unwrap_err();
        assert_eq!(error.downcast_ref::<BlockReadError>(), Some(&expected));

        // On a primary database, deleting `block_header_by_height` for a known `(height, hash)`
        // reports `BlockReadError::CorruptBlock` from `ReadRequest::BlockHeader`.
        let mut header_batch = DiskWriteBatch::new();
        header_batch.zs_delete(&db.cf_handle("block_header_by_height").unwrap(), height);
        db.write_batch(header_batch).unwrap();
        for query in [height.into(), block.hash().into()] {
            let error = read_state
                .clone()
                .oneshot(ReadRequest::BlockHeader(query))
                .await
                .unwrap_err();
            assert_eq!(
                error.downcast_ref::<BlockReadError>(),
                Some(&BlockReadError::CorruptBlock { height })
            );
        }
    })
    .await
    .unwrap();
}

/// Early mining work on a block is published once the block write task has computed it, and it
/// is withdrawn when the verifier's guard is dropped, or after a timeout.
#[tokio::test(start_paused = true)]
async fn mining_candidate_is_published_while_its_block_is_verified() {
    use tokio::sync::{oneshot, watch};
    use zebra_chain::work::difficulty::ParameterDifficulty;

    use super::{publish_mining_candidate, MINING_CANDIDATE_TIMEOUT};

    let _init_guard = zebra_test::init();

    let parent_hash = block::Hash([1; 32]);
    let chain_info = crate::GetBlockTemplateChainInfo {
        tip_hash: block::Hash([2; 32]),
        tip_height: Height(2),
        chain_history_root: None,
        expected_difficulty: Network::Mainnet.target_difficulty_limit().to_compact(),
        cur_time: 2.into(),
        min_time: 1.into(),
        max_time: 3.into(),
        chain_value_pools: Default::default(),
    };

    let candidates = watch::Sender::<Option<super::MiningCandidate>>::new(None);
    let mut changes = candidates.subscribe();
    let mut publications = crate::response::MiningCandidateChanges(candidates.subscribe());
    let published = || {
        candidates
            .borrow()
            .as_ref()
            .map(|candidate| (candidate.parent_hash, candidate.chain_info.clone()))
    };

    // Starts publishing the work for a block, like the state does. The returned sender is for
    // the block write task's answer.
    let start = || {
        let (rsp_tx, rsp_rx) = oneshot::channel();
        let (guard, verification) = watch::channel(());
        let task = tokio::spawn(publish_mining_candidate(
            rsp_rx,
            parent_hash,
            verification,
            candidates.clone(),
        ));

        (guard, rsp_tx, task)
    };

    // The work is published when the block write task answers with it.
    let (guard, answer, task) = start();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), changes.changed())
            .await
            .is_err(),
        "there is no work to publish before the block write task answers",
    );
    answer
        .send(Some(chain_info.clone()))
        .expect("the task waits for the answer");
    changes.changed().await.expect("the sender is in scope");
    assert_eq!(published(), Some((parent_hash, chain_info.clone())));
    publications.published().await;

    // Dropping the guard withdraws the work, as the verifier does when verification ends.
    drop(guard);
    changes.changed().await.expect("the sender is in scope");
    assert_eq!(published(), None);
    task.await.expect("the task doesn't panic");
    assert!(
        tokio::time::timeout(Duration::from_secs(1), publications.published())
            .await
            .is_err(),
        "a withdrawal is not a publication",
    );

    // A block that is rejected while its work is being computed never has its work published,
    // and neither does a block that the block write task has no work for.
    let (guard, answer, task) = start();
    drop(guard);
    answer
        .send(Some(chain_info.clone()))
        .expect("the task waits for the answer");
    task.await.expect("the task doesn't panic");

    let (_guard, answer, task) = start();
    answer.send(None).expect("the task waits for the answer");
    task.await.expect("the task doesn't panic");

    assert!(!changes.has_changed().expect("the sender is in scope"));

    // The work is withdrawn if verification takes too long.
    let (guard, answer, task) = start();
    answer
        .send(Some(chain_info))
        .expect("the task waits for the answer");
    changes.changed().await.expect("the sender is in scope");
    assert!(published().is_some());

    tokio::time::sleep(MINING_CANDIDATE_TIMEOUT).await;
    changes.changed().await.expect("the sender is in scope");
    assert_eq!(published(), None);
    task.await.expect("the task doesn't panic");

    drop(guard);
}

/// `RawBlocksByHeightRange` returns each finalized block's consensus serialization, stops at the
/// finalized tip, and tells a missing body apart from the tip.
#[tokio::test(flavor = "multi_thread")]
async fn raw_blocks_by_height_range_reads_finalized_serializations() {
    use crate::{BlockReadError, DiskWriteBatch, ReadResponse, TransactionLocation, WriteDisk};

    let _init_guard = zebra_test::init();
    tokio::time::timeout(Duration::from_secs(30), async {
        let serialized: Vec<_> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
            .iter()
            .take(4)
            .map(|(height, bytes)| (Height(*height), bytes.to_vec().into()))
            .collect();
        let blocks: Vec<Arc<Block>> = serialized
            .iter()
            .map(|(_, block): &(Height, SerializedBlock)| {
                block.as_ref().zcash_deserialize_into().unwrap()
            })
            .collect();
        let (_state, read_state, _, _) =
            populated_state_with_debug(blocks, &Network::Mainnet, true).await;

        let raw_blocks = |start, count| {
            read_state
                .clone()
                .oneshot(ReadRequest::RawBlocksByHeightRange {
                    start: Height(start),
                    count,
                })
        };

        // The range stops at the finalized tip, height 3, and is empty above it.
        assert_eq!(
            raw_blocks(1, 10).await.unwrap(),
            ReadResponse::RawBlocks(serialized[1..].to_vec()),
        );
        assert_eq!(
            raw_blocks(4, 10).await.unwrap(),
            ReadResponse::RawBlocks(Vec::new()),
        );

        // At most `count` blocks are returned.
        assert_eq!(
            raw_blocks(0, 2).await.unwrap(),
            ReadResponse::RawBlocks(serialized[..2].to_vec()),
        );

        // The size limit stops the range once the next block might not fit, but after the first.
        for (max_bytes, expected) in [
            (0, 1),
            (MAX_BLOCK_BYTES, 1),
            (MAX_BLOCK_BYTES + serialized[0].1.as_ref().len() as u64, 2),
        ] {
            let blocks = crate::service::read::raw_blocks_by_height_range(
                read_state.db(),
                Height(0),
                10,
                max_bytes,
            );
            assert_eq!(blocks.unwrap(), serialized[..expected]);
        }

        let tip = read_state.clone().oneshot(ReadRequest::FinalizedTip);
        let ReadResponse::Tip(Some((tip, _hash))) = tip.await.unwrap() else {
            panic!("the state has a finalized tip");
        };
        assert_eq!(tip, Height(3));

        // A missing body stops the range before it, and fails a range that starts at it.
        let height = Height(2);
        let db = read_state.db();
        let mut batch = DiskWriteBatch::new();
        batch.zs_delete_range(
            &db.cf_handle("tx_by_loc").unwrap(),
            TransactionLocation::min_for_height(height),
            TransactionLocation::min_for_height(height.next().unwrap()),
        );
        db.write_batch(batch).unwrap();

        assert_eq!(
            raw_blocks(0, 10).await.unwrap(),
            ReadResponse::RawBlocks(serialized[..2].to_vec()),
        );
        let error = raw_blocks(2, 10).await.unwrap_err();
        assert_eq!(
            error.downcast_ref::<BlockReadError>(),
            Some(&BlockReadError::BlockBodyUnavailable { height }),
        );

        // A block missing below the tip is an error, not the end of the chain.
        let height = Height(1);
        let mut batch = DiskWriteBatch::new();
        for column_family in ["block_header_by_height", "hash_by_height"] {
            batch.zs_delete(&db.cf_handle(column_family).unwrap(), height);
        }
        db.write_batch(batch).unwrap();

        assert_eq!(
            raw_blocks(0, 10).await.unwrap(),
            ReadResponse::RawBlocks(serialized[..1].to_vec()),
        );
        let error = raw_blocks(1, 10).await.unwrap_err();
        assert_eq!(
            error.downcast_ref::<BlockReadError>(),
            Some(&BlockReadError::CorruptBlock { height }),
        );
    })
    .await
    .unwrap();
}

async fn test_populated_state_responds_correctly(
    mut state: Buffer<BoxService<Request, Response, BoxError>, Request>,
) -> Result<()> {
    let blocks: Vec<Arc<Block>> = zebra_test::vectors::MAINNET_BLOCKS
        .range(0..=LAST_BLOCK_HEIGHT)
        .map(|(_, block_bytes)| block_bytes.zcash_deserialize_into().unwrap())
        .collect();

    let block_hashes: Vec<block::Hash> = blocks.iter().map(|block| block.hash()).collect();
    let block_headers: Vec<CountedHeader> = blocks
        .iter()
        .map(|block| CountedHeader {
            header: block.header.clone(),
        })
        .collect();

    for (ind, block) in blocks.into_iter().enumerate() {
        let mut transcript = vec![];
        let height = block.coinbase_height().unwrap();
        let hash = block.hash();

        transcript.push((
            Request::Depth(block.hash()),
            Ok(Response::Depth(Some(LAST_BLOCK_HEIGHT - height.0))),
        ));

        // these requests don't have any arguments, so we just do them once
        if ind == LAST_BLOCK_HEIGHT as usize {
            transcript.push((Request::Tip, Ok(Response::Tip(Some((height, hash))))));

            let locator_hashes = vec![
                block_hashes[LAST_BLOCK_HEIGHT as usize],
                block_hashes[(LAST_BLOCK_HEIGHT - 1) as usize],
                block_hashes[(LAST_BLOCK_HEIGHT - 2) as usize],
                block_hashes[(LAST_BLOCK_HEIGHT - 4) as usize],
                block_hashes[(LAST_BLOCK_HEIGHT - 8) as usize],
                block_hashes[0],
            ];

            transcript.push((
                Request::BlockLocator,
                Ok(Response::BlockLocator(locator_hashes)),
            ));
        }

        // Spec: transactions in the genesis block are ignored.
        if height.0 != 0 {
            for transaction in &block.transactions {
                let transaction_hash = transaction.hash();

                transcript.push((
                    Request::Transaction(transaction_hash),
                    Ok(Response::Transaction(Some(transaction.clone()))),
                ));
            }
        }

        transcript.push((
            Request::Block(hash.into()),
            Ok(Response::Block(Some(block.clone()))),
        ));

        transcript.push((
            Request::Block(height.into()),
            Ok(Response::Block(Some(block.clone()))),
        ));

        // Spec: transactions in the genesis block are ignored.
        if height.0 != 0 {
            for transaction in &block.transactions {
                let transaction_hash = transaction.hash();

                let from_coinbase = transaction.is_coinbase();
                for (index, output) in transaction.outputs().iter().cloned().enumerate() {
                    let outpoint = transparent::OutPoint::from_usize(transaction_hash, index);

                    let utxo = transparent::Utxo::new(output, height, from_coinbase);

                    transcript.push((Request::AwaitUtxo(outpoint), Ok(Response::Utxo(utxo))));
                }
            }
        }

        let mut append_locator_transcript = |split_ind| {
            let block_hashes = block_hashes.clone();
            let (known_hashes, next_hashes) = block_hashes.split_at(split_ind);

            let block_headers = block_headers.clone();
            let (_, next_headers) = block_headers.split_at(split_ind);

            // no stop
            transcript.push((
                Request::FindBlockHashes {
                    known_blocks: known_hashes.iter().rev().cloned().collect(),
                    stop: None,
                },
                Ok(Response::BlockHashes(next_hashes.to_vec())),
            ));

            transcript.push((
                Request::FindBlockHeaders {
                    known_blocks: known_hashes.iter().rev().cloned().collect(),
                    stop: None,
                },
                Ok(Response::BlockHeaders(next_headers.to_vec())),
            ));

            // stop at the next block
            transcript.push((
                Request::FindBlockHashes {
                    known_blocks: known_hashes.iter().rev().cloned().collect(),
                    stop: next_hashes.first().cloned(),
                },
                Ok(Response::BlockHashes(
                    next_hashes.first().iter().cloned().cloned().collect(),
                )),
            ));

            transcript.push((
                Request::FindBlockHeaders {
                    known_blocks: known_hashes.iter().rev().cloned().collect(),
                    stop: next_hashes.first().cloned(),
                },
                Ok(Response::BlockHeaders(
                    next_headers.first().iter().cloned().cloned().collect(),
                )),
            ));

            // stop at a block that isn't actually in the chain
            // tests bug #2789
            transcript.push((
                Request::FindBlockHashes {
                    known_blocks: known_hashes.iter().rev().cloned().collect(),
                    stop: Some(block::Hash([0xff; 32])),
                },
                Ok(Response::BlockHashes(next_hashes.to_vec())),
            ));

            transcript.push((
                Request::FindBlockHeaders {
                    known_blocks: known_hashes.iter().rev().cloned().collect(),
                    stop: Some(block::Hash([0xff; 32])),
                },
                Ok(Response::BlockHeaders(next_headers.to_vec())),
            ));
        };

        // split before the current block, and locate the current block
        append_locator_transcript(ind);

        // split after the current block, and locate the next block
        append_locator_transcript(ind + 1);

        let transcript = Transcript::from(transcript);
        transcript.check(&mut state).await?;
    }

    Ok(())
}

#[tokio::main]
async fn populate_and_check(blocks: Vec<Arc<Block>>) -> Result<()> {
    let (state, _, _, _) = populated_state(blocks, &Network::Mainnet).await;
    test_populated_state_responds_correctly(state).await?;
    Ok(())
}

fn out_of_order_committing_strategy() -> BoxedStrategy<Vec<Arc<Block>>> {
    let blocks = zebra_test::vectors::MAINNET_BLOCKS
        .range(0..=LAST_BLOCK_HEIGHT)
        .map(|(_, block_bytes)| block_bytes.zcash_deserialize_into::<Arc<Block>>().unwrap())
        .collect::<Vec<_>>();

    Just(blocks).prop_shuffle().boxed()
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_state_still_responds_to_requests() -> Result<()> {
    let _init_guard = zebra_test::init();

    let block =
        zebra_test::vectors::BLOCK_MAINNET_419200_BYTES.zcash_deserialize_into::<Arc<Block>>()?;

    let iter = vec![
        // No checks for SemanticallyVerifiedBlock or CommitCheckpointVerifiedBlock because empty state
        // precondition doesn't matter to them
        (Request::Depth(block.hash()), Ok(Response::Depth(None))),
        (Request::Tip, Ok(Response::Tip(None))),
        (Request::BlockLocator, Ok(Response::BlockLocator(vec![]))),
        (
            Request::Transaction(transaction::Hash([0; 32])),
            Ok(Response::Transaction(None)),
        ),
        (
            Request::Block(block.hash().into()),
            Ok(Response::Block(None)),
        ),
        (
            Request::Block(block.coinbase_height().unwrap().into()),
            Ok(Response::Block(None)),
        ),
        // No check for AwaitUTXO because it will wait if the UTXO isn't present
        (
            Request::FindBlockHashes {
                known_blocks: vec![block.hash()],
                stop: None,
            },
            Ok(Response::BlockHashes(Vec::new())),
        ),
        (
            Request::FindBlockHeaders {
                known_blocks: vec![block.hash()],
                stop: None,
            },
            Ok(Response::BlockHeaders(Vec::new())),
        ),
    ]
    .into_iter();
    let transcript = Transcript::from(iter);

    let network = Network::Mainnet;
    let state = init_test(&network).await;

    transcript.check(state).await?;

    Ok(())
}

#[test]
fn state_behaves_when_blocks_are_committed_in_order() -> Result<()> {
    let _init_guard = zebra_test::init();

    let blocks = zebra_test::vectors::MAINNET_BLOCKS
        .range(0..=LAST_BLOCK_HEIGHT)
        .map(|(_, block_bytes)| block_bytes.zcash_deserialize_into::<Arc<Block>>().unwrap())
        .collect();

    populate_and_check(blocks)?;

    Ok(())
}

const DEFAULT_PARTIAL_CHAIN_PROPTEST_CASES: u32 = 2;

/// The legacy chain limit for tests.
const TEST_LEGACY_CHAIN_LIMIT: usize = 100;

/// Check more blocks than the legacy chain limit.
const OVER_LEGACY_CHAIN_LIMIT: u32 = TEST_LEGACY_CHAIN_LIMIT as u32 + 10;

/// Check fewer blocks than the legacy chain limit.
const UNDER_LEGACY_CHAIN_LIMIT: u32 = TEST_LEGACY_CHAIN_LIMIT as u32 - 10;

proptest! {
    #![proptest_config(
        proptest::test_runner::Config::with_cases(env::var("PROPTEST_CASES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_PARTIAL_CHAIN_PROPTEST_CASES))
    )]

    /// Test out of order commits of continuous block test vectors from genesis onward.
    #[test]
    fn state_behaves_when_blocks_are_committed_out_of_order(blocks in out_of_order_committing_strategy()) {
        let _init_guard = zebra_test::init();

        populate_and_check(blocks).unwrap();
    }

    /// Test blocks that are less than the NU5 activation height.
    #[test]
    fn some_block_less_than_network_upgrade(
        (network, nu_activation_height, chain) in partial_nu5_chain_strategy(4, true, UNDER_LEGACY_CHAIN_LIMIT, NetworkUpgrade::Canopy)
    ) {
        let response = crate::service::check::legacy_chain(nu_activation_height, chain.into_iter().rev().map(Ok), &network, TEST_LEGACY_CHAIN_LIMIT)
            .map_err(|error| error.to_string());

        prop_assert_eq!(response, Ok(()));
    }

    /// Test the maximum amount of blocks to check before chain is declared to be legacy.
    #[test]
    fn no_transaction_with_network_upgrade(
        (network, nu_activation_height, chain) in partial_nu5_chain_strategy(4, true, OVER_LEGACY_CHAIN_LIMIT, NetworkUpgrade::Canopy)
    ) {
        let tip_height = chain
            .last()
            .expect("chain contains at least one block")
            .coinbase_height()
            .expect("chain contains valid blocks");

        let response = crate::service::check::legacy_chain(nu_activation_height, chain.into_iter().rev().map(Ok), &network, TEST_LEGACY_CHAIN_LIMIT)
            .map_err(|error| error.to_string());

        prop_assert_eq!(
            response,
            Err(format!(
                "could not find any transactions in recent blocks: checked {TEST_LEGACY_CHAIN_LIMIT} blocks back from {tip_height:?}",
            ))
        );
    }

    /// Test the `Block.check_transaction_network_upgrade()` error inside the legacy check.
    #[test]
    fn at_least_one_transaction_with_inconsistent_network_upgrade(
        (network, nu_activation_height, chain) in partial_nu5_chain_strategy(5, false, OVER_LEGACY_CHAIN_LIMIT, NetworkUpgrade::Nu5)
    ) {
        // this test requires that an invalid block is encountered
        // before a valid block (and before the check gives up),
        // but setting `transaction_has_valid_network_upgrade` to false
        // sometimes generates blocks with all valid (or missing) network upgrades

        // we must check at least one block, and the first checked block must be invalid
        let first_checked_block = chain
            .iter()
            .rev()
            .take_while(|block| block.coinbase_height().unwrap() >= nu_activation_height)
            .take(100)
            .next();
        prop_assume!(first_checked_block.is_some());
        prop_assume!(
            first_checked_block
                .unwrap()
                .check_transaction_network_upgrade_consistency(&network)
                .is_err()
        );

        let response = crate::service::check::legacy_chain(
            nu_activation_height,
            chain.clone().into_iter().rev().map(Ok),
            &network,
            TEST_LEGACY_CHAIN_LIMIT,
        ).map_err(|error| error.to_string());

        prop_assert_eq!(
            response,
            Err("inconsistent network upgrade found in transaction: WrongTransactionConsensusBranchId".into()),
            "first: {:?}, last: {:?}",
            chain.first().map(|block| block.coinbase_height()),
            chain.last().map(|block| block.coinbase_height()),
        );
    }

    /// Test there is at least one transaction with a valid `network_upgrade` in the legacy check.
    #[test]
    fn at_least_one_transaction_with_valid_network_upgrade(
        (network, nu_activation_height, chain) in partial_nu5_chain_strategy(5, true, UNDER_LEGACY_CHAIN_LIMIT, NetworkUpgrade::Nu5)
    ) {
        let response = crate::service::check::legacy_chain(nu_activation_height, chain.into_iter().rev().map(Ok), &network, TEST_LEGACY_CHAIN_LIMIT)
            .map_err(|error| error.to_string());

        prop_assert_eq!(response, Ok(()));
    }

    /// Test that the value pool is updated accordingly.
    ///
    /// 1. Generate a finalized chain and some non-finalized blocks.
    /// 2. Check that initially the value pool is empty.
    /// 3. Commit the finalized blocks and check that the value pool is updated accordingly.
    /// 4. Commit the non-finalized blocks and check that the value pool is also updated
    ///    accordingly.
    #[test]
    fn value_pool_is_updated(
        (network, finalized_blocks, non_finalized_blocks)
            in continuous_empty_blocks_from_test_vectors(),
    ) {
        let _init_guard = zebra_test::init();
        let (mut state_service, _, _, _) = Runtime::new().unwrap().block_on(async {
            // We're waiting to verify each block here, so we don't need the maximum checkpoint height.
            StateService::new(Config::ephemeral(), &network, Height::MAX, 0).await
        });

        prop_assert_eq!(state_service.read_service.db.finalized_value_pool(), ValueBalance::zero());
        prop_assert_eq!(
            state_service.read_service.latest_non_finalized_state().best_chain().map(|chain| chain.chain_value_pools).unwrap_or_else(ValueBalance::zero),
            ValueBalance::zero()
        );

        // the slow start rate for the first few blocks, as in the spec
        const SLOW_START_RATE: i64 = 62500;
        // the expected transparent pool value, calculated using the slow start rate
        let mut expected_transparent_pool = ValueBalance::zero();

        let mut expected_finalized_value_pool = Ok(ValueBalance::zero());
        for block in finalized_blocks {
            // the genesis block has a zero-valued transparent output,
            // which is not included in the UTXO set
            if block.height > block::Height(0) {
                let utxos = &block.new_outputs.iter().map(|(k, ordered_utxo)| (*k, ordered_utxo.utxo.clone())).collect();
                let block_value_pool = &block.block.chain_value_pool_change(utxos, DeferredPoolBalanceChange::zero(), &network, expected_finalized_value_pool.clone()?.constrain()?)?;
                expected_finalized_value_pool += *block_value_pool;
            }

            let result_receiver = state_service.queue_and_commit_to_finalized_state(block.clone());
            let result = result_receiver.blocking_recv();

            prop_assert!(result.is_ok(), "unexpected failed finalized block commit: {:?}", result);

            prop_assert_eq!(
                state_service.read_service.db.finalized_value_pool(),
                expected_finalized_value_pool.clone()?.constrain()?
            );

            let transparent_value = SLOW_START_RATE * i64::from(block.height.0);
            let transparent_value = transparent_value.try_into().unwrap();
            let transparent_value = ValueBalance::from_transparent_amount(transparent_value);
            expected_transparent_pool = (expected_transparent_pool + transparent_value).unwrap();
            prop_assert_eq!(
                state_service.read_service.db.finalized_value_pool(),
                expected_transparent_pool
            );
        }

        let mut expected_non_finalized_value_pool = Ok(expected_finalized_value_pool?);
        for block in non_finalized_blocks {
            let utxos = block.new_outputs.clone();
            let block_value_pool = &block.block.chain_value_pool_change(&transparent::utxos_from_ordered_utxos(utxos), DeferredPoolBalanceChange::zero(), &network, expected_non_finalized_value_pool.clone()?.constrain()?)?;
            expected_non_finalized_value_pool += *block_value_pool;

            let result_receiver = state_service.queue_and_commit_to_non_finalized_state(block.clone(), None);
            let result = result_receiver.blocking_recv();

            prop_assert!(result.is_ok(), "unexpected failed non-finalized block commit: {:?}", result);

            prop_assert_eq!(
                state_service.read_service.latest_non_finalized_state().best_chain().unwrap().chain_value_pools,
                expected_non_finalized_value_pool.clone()?.constrain()?
            );

            let transparent_value = SLOW_START_RATE * i64::from(block.height.0);
            let transparent_value = transparent_value.try_into().unwrap();
            let transparent_value = ValueBalance::from_transparent_amount(transparent_value);
            expected_transparent_pool = (expected_transparent_pool + transparent_value).unwrap();
            prop_assert_eq!(
                state_service.read_service.latest_non_finalized_state().best_chain().unwrap().chain_value_pools,
                expected_transparent_pool
            );
        }
    }
}

proptest! {
    #![proptest_config(
        proptest::test_runner::Config::with_cases(1)
    )]

    /// Test that the best tip height is updated accordingly.
    ///
    /// 1. Generate a finalized chain and some non-finalized blocks.
    /// 2. Check that initially the best tip height is empty.
    /// 3. Commit the finalized blocks, await each tip notification, and check the best tip height.
    /// 4. Commit the non-finalized blocks and check that the best tip height is also updated
    ///    accordingly.
    #[test]
    fn chain_tip_sender_is_updated(
        (network, finalized_blocks, non_finalized_blocks)
            in continuous_empty_blocks_from_test_vectors(),
    ) {
        let _init_guard = zebra_test::init();

        let runtime = Runtime::new().unwrap();
        let (mut state_service, _read_only_state_service, mut latest_chain_tip, mut chain_tip_change) =
            runtime.block_on(async {
                // Each block is committed separately, so the maximum checkpoint height is unused.
                StateService::new(Config::ephemeral(), &network, Height::MAX, 0).await
            });

        prop_assert_eq!(latest_chain_tip.best_tip_height(), None);
        prop_assert_eq!(chain_tip_change.last_tip_change(), None);

        for block in finalized_blocks {
            let expected_block = block.clone();

            let expected_action = if expected_block.height == block::Height(0) {
                // 0: reset on initialization.
                //
                // The mempool verifies transactions against the next block height, so the
                // reset for an upgrade activating at height `H` happens when the tip reaches
                // `H - 1`. The only activation height whose predecessor is in the test vectors
                // is BeforeOverwinter (height 1), so its reset coincides with the genesis block
                // at height 0, which already resets on initialization.
                TipAction::reset_with(expected_block.clone().into())
            } else {
                TipAction::grow_with(expected_block.clone().into())
            };

            let result_receiver = state_service.queue_and_commit_to_finalized_state(block);
            let result = result_receiver.blocking_recv();

            prop_assert!(result.is_ok(), "unexpected failed finalized block commit: {:?}", result);

            // Await publication without consuming the tip action checked below.
            runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(30), latest_chain_tip.best_tip_changed())
                    .await
                    .expect("the committed block's tip notification should arrive")
                    .expect("the state service keeps the tip channel open");
            });

            prop_assert_eq!(latest_chain_tip.best_tip_height(), Some(expected_block.height));
            prop_assert_eq!(chain_tip_change.last_tip_change(), Some(expected_action));
        }

        for block in non_finalized_blocks {
            let expected_block = block.clone();

            // Non-finalized blocks are continuous with the finalized tip and always at height
            // >= 1 (genesis is always finalized). The reset for an upgrade activating at height
            // `H` happens when the tip reaches `H - 1`, and the only activation height with a
            // predecessor in the test vectors is BeforeOverwinter (height 1, predecessor height
            // 0, which is always finalized). So no non-finalized block triggers an activation
            // reset: they all grow.
            let expected_action = TipAction::grow_with(expected_block.clone().into());

            let result_receiver = state_service.queue_and_commit_to_non_finalized_state(block, None);
            let result = result_receiver.blocking_recv();

            prop_assert!(result.is_ok(), "unexpected failed non-finalized block commit: {:?}", result);

            // Await publication without consuming the tip action checked below.
            runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(30), latest_chain_tip.best_tip_changed())
                    .await
                    .expect("the committed block's tip notification should arrive")
                    .expect("the state service keeps the tip channel open");
            });

            prop_assert_eq!(latest_chain_tip.best_tip_height(), Some(expected_block.height));
            prop_assert_eq!(chain_tip_change.last_tip_change(), Some(expected_action));
        }
    }
}

/// Test strategy to generate a chain split in two from the test vectors.
///
/// Selects either the mainnet or testnet chain test vector and randomly splits the chain in two
/// lists of blocks. The first containing the blocks to be finalized (which always includes at
/// least the genesis block) and the blocks to be stored in the non-finalized state.
fn continuous_empty_blocks_from_test_vectors() -> impl Strategy<
    Value = (
        Network,
        SummaryDebug<Vec<CheckpointVerifiedBlock>>,
        SummaryDebug<Vec<SemanticallyVerifiedBlock>>,
    ),
> {
    any::<Network>()
        .prop_flat_map(|network| {
            // Select the test vector based on the network
            let raw_blocks = network.blockchain_map();

            // Transform the test vector's block bytes into a vector of `SemanticallyVerifiedBlock`s.
            let blocks: Vec<_> = raw_blocks
                .iter()
                .map(|(_height, &block_bytes)| {
                    let mut block_reader: &[u8] = block_bytes;
                    let mut block = Block::zcash_deserialize(&mut block_reader)
                        .expect("Failed to deserialize block from test vector");

                    let coinbase = transaction_v4_from_coinbase(&block.transactions[0]);
                    block.transactions = vec![Arc::new(coinbase)];

                    Arc::new(block).prepare()
                })
                .collect();

            // Always finalize the genesis block
            let finalized_blocks_count = 1..=blocks.len();

            (Just(network), Just(blocks), finalized_blocks_count)
        })
        .prop_map(|(network, mut blocks, finalized_blocks_count)| {
            let non_finalized_blocks = blocks.split_off(finalized_blocks_count);
            let finalized_blocks: Vec<_> =
                blocks.into_iter().map(CheckpointVerifiedBlock).collect();

            (
                network,
                finalized_blocks.into(),
                non_finalized_blocks.into(),
            )
        })
}

/// Opening a read-only state against an existing but empty cache directory (no database on
/// disk) must fail with [`StateInitError::ReadOnlyDatabaseNotFound`] rather than silently
/// creating a new, empty database.
#[test]
fn read_only_open_with_no_database_returns_error() {
    let network = Network::Mainnet;

    // An existing, readable, but empty cache directory: it contains no database.
    let cache_dir =
        tempfile::tempdir().expect("creating a temporary cache directory should succeed");
    let config = Config {
        cache_dir: cache_dir.path().to_path_buf(),
        ephemeral: false,
        ..Config::default()
    };

    match super::init_read_only(config, &network) {
        Err(crate::StateInitError::ReadOnlyDatabaseNotFound { .. }) => {}
        Err(other) => panic!("expected ReadOnlyDatabaseNotFound, got: {other:?}"),
        Ok(_) => panic!("expected an error when opening a read-only state with no database"),
    }
}

/// Opening a read-only state against a missing or unreadable cache directory must fail with a
/// typed [`StateInitError::ReadOnlyCacheDirUnreadable`] rather than panicking while reading the
/// on-disk format version.
#[test]
fn read_only_open_with_unreadable_cache_dir_returns_error() {
    let network = Network::Mainnet;

    // A cache directory that does not exist. `read_dir` fails for a missing directory the same way
    // it does for an unreadable one, without depending on filesystem permissions (which `root`
    // ignores, so a chmod-based unreadable directory would not be a reliable test under CI).
    let parent = tempfile::tempdir().expect("creating a temporary directory should succeed");
    let config = Config {
        cache_dir: parent.path().join("missing"),
        ephemeral: false,
        ..Config::default()
    };

    match super::init_read_only(config, &network) {
        Err(crate::StateInitError::ReadOnlyCacheDirUnreadable { .. }) => {}
        Err(other) => panic!("expected ReadOnlyCacheDirUnreadable, got: {other:?}"),
        Ok(_) => {
            panic!("expected an error when opening a read-only state with an unreadable cache dir")
        }
    }
}

/// Opening a read-only state with an ephemeral database configured must fail with
/// [`StateInitError::ReadOnlyEphemeralConflict`]: a read-only secondary follows another
/// process's primary database and must never delete it, so it cannot also be ephemeral
/// (which would delete the primary's files on drop).
#[test]
fn read_only_open_with_ephemeral_config_returns_error() {
    let network = Network::Mainnet;

    // While `ephemeral: true` should make `cache_dir` irrelevant, we had
    // instances where a bug would try to read the `cache_dir` before checking
    // `ephemeral`, so we use a missing directory to ensure that `ephemeral` is
    // checked first.
    let parent = tempfile::tempdir().expect("creating a temporary directory should succeed");
    let config = Config {
        ephemeral: true,
        cache_dir: parent.path().join("missing"),
        ..Config::default()
    };

    match super::init_read_only(config, &network) {
        Err(crate::StateInitError::ReadOnlyEphemeralConflict) => {}
        Err(other) => panic!("expected ReadOnlyEphemeralConflict, got: {other:?}"),
        Ok(_) => {
            panic!("expected an error when opening a read-only state with an ephemeral config")
        }
    }
}

/// Returns a copy of `block` with one byte of its coinbase miner data flipped.
///
/// ZIP-244 excludes scriptSigs from v5 transaction IDs, so the block hash is unchanged,
/// but the authorizing data commitment is not.
fn coinbase_authorization_twin(block: &Arc<Block>) -> Arc<Block> {
    let mut coinbase = block.transactions[0]
        .zcash_serialize_to_vec()
        .expect("coinbase serializes");

    // A v5 header is 20 bytes, followed by the input count and the 36-byte null prevout.
    const SCRIPT_LEN_OFFSET: usize = 20 + 1 + 36;
    assert_eq!(
        coinbase[SCRIPT_LEN_OFFSET - 4..SCRIPT_LEN_OFFSET],
        [0xff; 4]
    );
    let script_end = SCRIPT_LEN_OFFSET + 1 + usize::from(coinbase[SCRIPT_LEN_OFFSET]);
    coinbase[script_end - 1] ^= 0x01;

    let coinbase: transaction::Transaction = coinbase
        .zcash_deserialize_into()
        .expect("mutated coinbase parses");

    let mut twin = block.clone();
    Arc::make_mut(&mut twin).transactions[0] = Arc::new(coinbase);
    twin
}

/// Returns a ledger strategy for a Testnet that activates NU5 at height 7, so the generated
/// chain has v5 transactions and the finalized state checks the authorizing data commitment.
fn nu5_ledger_strategy() -> BoxedStrategy<LedgerState> {
    // Keep this early-upgrade schedule within the monetary cap.
    let network = ParametersBuilder::default()
        .with_slow_start_interval(Height::MIN)
        .with_activation_heights(ConfiguredActivationHeights {
            before_overwinter: Some(1),
            overwinter: Some(2),
            sapling: Some(3),
            blossom: Some(4),
            heartwood: Some(5),
            canopy: Some(6),
            nu5: Some(7),
            ..Default::default()
        })
        .expect("valid activation heights")
        .extend_funding_streams()
        .expect("valid funding streams")
        .to_network()
        .expect("valid test network");

    LedgerState::genesis_strategy(Some(network), NetworkUpgrade::Nu5, 5, false)
}

/// Checks that after a checkpoint block fails the finalized commitment check, no block above the
/// finalized tip is reported as known or left waiting in the queue, so the syncer can download
/// them again and the honest range commits without a restart.
///
/// Covers blocks dropped by the write task, queued before the reset, arriving after the reset,
/// and queued behind a gap while the range is re-sent out of order.
#[test]
fn rejected_checkpoint_range_can_be_downloaded_again() -> Result<()> {
    let _init_guard = zebra_test::init();

    let ledger_strategy = nu5_ledger_strategy();

    proptest!(
        ProptestConfig::with_cases(1),
        |((chain, _count, network, _history_tree) in PreparedChain::default()
            .with_ledger_strategy(ledger_strategy)
            .with_valid_commitments()
            .no_shrink())| {
            let nu5_height = NetworkUpgrade::Nu5.activation_height(&network).unwrap();
            let honest_index = chain.iter().position(|block| block.height == nu5_height).unwrap();
            let range = &chain[honest_index..honest_index + 4];
            let parent_height = chain[honest_index - 1].height;

            let twin = coinbase_authorization_twin(&range[0].block);
            prop_assert_eq!(twin.hash(), range[0].hash);
            prop_assert_ne!(twin.auth_data_root(), range[0].block.auth_data_root());

            let runtime = Runtime::new().unwrap();
            // A large concurrency limit makes every block "close to the final checkpoint".
            let (mut state, _, _, _) = runtime.block_on(StateService::new(
                Config::ephemeral(),
                &network,
                range[3].height,
                1_000,
            ));

            for block in chain.iter().take(honest_index) {
                state
                    .queue_and_commit_to_finalized_state(CheckpointVerifiedBlock::from(block.block.clone()))
                    .blocking_recv()
                    .expect("write task responds")
                    .expect("valid prefix commits");
            }

            let checkpoint_verified = |index: usize| CheckpointVerifiedBlock::from(range[index].block.clone());
            let known_block = |state: &mut StateService, index: usize| {
                runtime
                    .block_on(state.call(Request::KnownBlock(range[index].hash)))
                    .expect("KnownBlock succeeds")
            };

            // The first child is sent right behind the twin, and the third one waits in the queue
            // for its parent when the twin fails.
            let twin_rx = state.queue_and_commit_to_finalized_state(CheckpointVerifiedBlock::from(twin));
            let child_rx = state.queue_and_commit_to_finalized_state(checkpoint_verified(1));
            let queued_rx = state.queue_and_commit_to_finalized_state(checkpoint_verified(3));

            let twin_error = twin_rx.blocking_recv().expect("write task responds").expect_err("twin is rejected");
            prop_assert!(
                matches!(
                    twin_error.inner(),
                    CommitBlockError::ValidateContextError(error)
                        if matches!(
                            **error,
                            ValidateContextError::InvalidBlockCommitment(
                                block::CommitmentError::InvalidChainHistoryBlockTxAuthCommitment { .. }
                            )
                        )
                ),
                "unexpected twin error: {twin_error:?}"
            );
            // The write task drops the child after it sends the reset, so waiting for the child's
            // response also guarantees the reset is queued before the checks below.
            prop_assert!(child_rx.blocking_recv().is_err(), "dropped child gets no response");
            prop_assert_eq!(state.read_service.db.finalized_tip_height(), Some(parent_height));

            // The second child reaches the state after the reset, ahead of the reset height.
            let late_rx = state.queue_and_commit_to_finalized_state(checkpoint_verified(2));

            // The reset fails the queued block, and the late block is failed instead of queued.
            for rx in [queued_rx, late_rx] {
                let error = rx
                    .blocking_recv()
                    .expect("state responds")
                    .expect_err("block above the reset is failed");
                prop_assert!(
                    matches!(error.inner(), CommitBlockError::WriteTaskExited),
                    "unexpected error: {error:?}"
                );
            }
            prop_assert!(state.finalized_state_queued_blocks.is_empty());
            for index in 0..range.len() {
                prop_assert_eq!(known_block(&mut state, index), Response::KnownBlock(None));
            }

            // The range is sent again out of order: the fourth block waits for the third one,
            // and it isn't reported as known until it is sent.
            for index in [0, 1] {
                state
                    .queue_and_commit_to_finalized_state(checkpoint_verified(index))
                    .blocking_recv()
                    .expect("write task responds")
                    .expect("honest block commits");
            }
            let queued_rx = state.queue_and_commit_to_finalized_state(checkpoint_verified(3));
            for index in [2, 3] {
                prop_assert_eq!(known_block(&mut state, index), Response::KnownBlock(None));
            }

            state
                .queue_and_commit_to_finalized_state(checkpoint_verified(2))
                .blocking_recv()
                .expect("write task responds")
                .expect("honest block commits");
            prop_assert_eq!(
                queued_rx.blocking_recv().expect("write task responds").expect("queued block commits"),
                range[3].hash
            );
            prop_assert_eq!(state.read_service.db.finalized_tip_height(), Some(range[3].height));
        }
    );

    Ok(())
}

/// A semantically verified block that names a checkpoint verified block below the final
/// checkpoint as its parent can't end checkpoint sync, whether it's queued after its parent is
/// committed or before. The switch happens once the final checkpoint is committed.
#[test]
fn forged_child_does_not_end_checkpoint_sync() -> Result<()> {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let blocks: Vec<Arc<Block>> = network
        .blockchain_map()
        .range(0..=9)
        .map(|(_height, bytes)| bytes.zcash_deserialize_into().map(Arc::new))
        .collect::<Result<_, _>>()?;
    let max_checkpoint_height = Height(8);

    let runtime = Runtime::new()?;
    let (mut state, _, _, _) = runtime.block_on(StateService::new(
        Config::ephemeral(),
        &network,
        max_checkpoint_height,
        0,
    ));

    let commit_checkpoint = |state: &mut StateService, height: usize| {
        state
            .queue_and_commit_to_finalized_state(CheckpointVerifiedBlock::from(
                blocks[height].clone(),
            ))
            .blocking_recv()
            .expect("write task responds")
            .expect("checkpoint verified block commits");
    };
    // The real block above the final checkpoint, re-parented onto a lower checkpoint block.
    let forged_child = |parent: usize| {
        let mut block = Arc::unwrap_or_clone(blocks[9].clone());
        Arc::make_mut(&mut block.header).previous_block_hash = blocks[parent].hash();
        Arc::new(block).prepare()
    };
    let assert_forged_child_rejected = |error: crate::CommitSemanticallyVerifiedError| {
        assert!(
            matches!(
                error.inner(),
                CommitBlockError::ValidateContextError(error)
                    if matches!(**error, ValidateContextError::NonSequentialFinalizedChild { .. })
            ),
            "unexpected error: {error:?}"
        );
        assert_eq!(error.inner().misbehavior_score(), 100);
    };

    for height in 0..=5 {
        commit_checkpoint(&mut state, height);
    }
    assert!(!state.checkpoint_handoff_is_ready());

    // A child of the committed tip is rejected before it's queued.
    let rejected = state
        .queue_and_commit_to_non_finalized_state(forged_child(5), None)
        .try_recv()
        .expect("forged child is answered before it's queued")
        .expect_err("forged child is rejected");
    assert_forged_child_rejected(rejected);
    assert!(state.block_write_sender.finalized.is_some());

    // A child of a checkpoint block that hasn't arrived yet is rejected when its parent is sent.
    let mut queued_rx = state.queue_and_commit_to_non_finalized_state(forged_child(7), None);
    assert!(state.block_write_sender.finalized.is_some());
    commit_checkpoint(&mut state, 6);
    commit_checkpoint(&mut state, 7);
    let rejected = queued_rx
        .try_recv()
        .expect("forged child is answered when its parent is sent")
        .expect_err("forged child is rejected");
    assert_forged_child_rejected(rejected);
    assert!(state.block_write_sender.finalized.is_some());

    // The honest switch still happens at the final checkpoint.
    commit_checkpoint(&mut state, 8);
    assert!(state.checkpoint_handoff_is_ready());
    let _honest_rx =
        state.queue_and_commit_to_non_finalized_state(blocks[9].clone().prepare(), None);
    assert!(state.block_write_sender.finalized.is_none());

    Ok(())
}

/// A forged child queued while its checkpoint parent is in the write channel is rejected at the
/// switch to full validation.
#[test]
fn forged_child_of_unwritten_parent_is_rejected_at_handoff() -> Result<()> {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let blocks: Vec<Arc<Block>> = network
        .blockchain_map()
        .range(0..=9)
        .map(|(_height, bytes)| bytes.zcash_deserialize_into().map(Arc::new))
        .collect::<Result<_, _>>()?;

    let runtime = Runtime::new()?;
    let (mut state, _, _, _) = runtime.block_on(StateService::new(
        Config::ephemeral(),
        &network,
        Height(8),
        0,
    ));

    let commit_checkpoint = |state: &mut StateService, height: usize| {
        state
            .queue_and_commit_to_finalized_state(CheckpointVerifiedBlock::from(
                blocks[height].clone(),
            ))
            .blocking_recv()
            .expect("write task responds")
            .expect("checkpoint verified block commits");
    };

    for height in 0..=5 {
        commit_checkpoint(&mut state, height);
    }

    // Hold block 6 in a substitute write channel, so it's sent but not written.
    let (held_tx, mut held_rx) = tokio::sync::mpsc::unbounded_channel();
    let write_sender = state
        .block_write_sender
        .finalized
        .replace(held_tx)
        .expect("checkpoint sync is running");
    let parent_rx =
        state.queue_and_commit_to_finalized_state(CheckpointVerifiedBlock::from(blocks[6].clone()));
    let held_parent = held_rx.try_recv().expect("block 6 is sent");
    assert_eq!(state.read_service.db.height(blocks[6].hash()), None);

    let mut forged = Arc::unwrap_or_clone(blocks[9].clone());
    Arc::make_mut(&mut forged.header).previous_block_hash = blocks[6].hash();
    let mut forged_rx =
        state.queue_and_commit_to_non_finalized_state(Arc::new(forged).prepare(), None);
    assert!(matches!(
        forged_rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));

    // Write block 6, finish checkpoint sync, and switch with the honest block 9.
    assert!(
        write_sender.send(held_parent).is_ok(),
        "write task is running"
    );
    state.block_write_sender.finalized = Some(write_sender);
    parent_rx
        .blocking_recv()
        .expect("write task responds")
        .expect("block 6 commits");
    commit_checkpoint(&mut state, 7);
    commit_checkpoint(&mut state, 8);
    let _honest_rx =
        state.queue_and_commit_to_non_finalized_state(blocks[9].clone().prepare(), None);
    assert!(state.block_write_sender.finalized.is_none());

    let rejected = forged_rx
        .try_recv()
        .expect("forged child is answered at the switch")
        .expect_err("forged child is rejected");
    assert_eq!(rejected.inner().misbehavior_score(), 100);
    assert!(!state
        .non_finalized_state_queued_blocks
        .has_queued_children(blocks[6].hash()));

    Ok(())
}

/// An honest block queued before the final checkpoint commits isn't rejected, and commits after
/// the switch to full validation.
#[test]
fn honest_child_queued_before_final_checkpoint_commits() -> Result<()> {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let blocks: Vec<Arc<Block>> = network
        .blockchain_map()
        .range(0..=10)
        .map(|(_height, bytes)| bytes.zcash_deserialize_into().map(Arc::new))
        .collect::<Result<_, _>>()?;

    let runtime = Runtime::new()?;
    let (mut state, _, _, _) = runtime.block_on(StateService::new(
        Config::ephemeral(),
        &network,
        Height(8),
        0,
    ));

    for block in &blocks[..=7] {
        state
            .queue_and_commit_to_finalized_state(CheckpointVerifiedBlock::from(block.clone()))
            .blocking_recv()
            .expect("write task responds")
            .expect("checkpoint verified block commits");
    }

    // The first block above the final checkpoint arrives before the final checkpoint.
    let mut child_rx =
        state.queue_and_commit_to_non_finalized_state(blocks[9].clone().prepare(), None);
    assert!(matches!(
        child_rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));

    state
        .queue_and_commit_to_finalized_state(CheckpointVerifiedBlock::from(blocks[8].clone()))
        .blocking_recv()
        .expect("write task responds")
        .expect("final checkpoint commits");
    assert!(matches!(
        child_rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));

    // The next block triggers the switch, and both commit.
    let grandchild_rx =
        state.queue_and_commit_to_non_finalized_state(blocks[10].clone().prepare(), None);
    assert!(state.block_write_sender.finalized.is_none());
    assert_eq!(
        child_rx.blocking_recv().expect("child is answered")?,
        blocks[9].hash()
    );
    assert_eq!(
        grandchild_rx
            .blocking_recv()
            .expect("grandchild is answered")?,
        blocks[10].hash()
    );

    Ok(())
}

/// Blocks queued above the final checkpoint commit after the next request of any kind, once the
/// final checkpoint is on disk.
#[test]
fn queued_children_of_final_checkpoint_commit_after_any_request() -> Result<()> {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let blocks: Vec<Arc<Block>> = network
        .blockchain_map()
        .range(0..=10)
        .map(|(_height, bytes)| bytes.zcash_deserialize_into().map(Arc::new))
        .collect::<Result<_, _>>()?;

    let runtime = Runtime::new()?;
    let (mut state, _, _, _) = runtime.block_on(StateService::new(
        Config::ephemeral(),
        &network,
        Height(8),
        0,
    ));

    let commit_checkpoint = |state: &mut StateService, height: usize| {
        state
            .queue_and_commit_to_finalized_state(CheckpointVerifiedBlock::from(
                blocks[height].clone(),
            ))
            .blocking_recv()
            .expect("write task responds")
            .expect("checkpoint verified block commits");
    };
    let is_switched_after_a_request = |state: &mut StateService| {
        runtime
            .block_on(async {
                let request = Request::KnownBlock(blocks[9].hash());
                state.ready().await?.call(request).await
            })
            .expect("the state answers");
        state.block_write_sender.finalized.is_none()
    };

    for height in 0..=7 {
        commit_checkpoint(&mut state, height);
    }
    let child_rx = state.queue_and_commit_to_non_finalized_state(blocks[9].clone().prepare(), None);
    let grandchild_rx =
        state.queue_and_commit_to_non_finalized_state(blocks[10].clone().prepare(), None);
    assert!(
        !is_switched_after_a_request(&mut state),
        "the final checkpoint is still missing"
    );

    commit_checkpoint(&mut state, 8);
    assert!(is_switched_after_a_request(&mut state));

    for (rx, block) in [(child_rx, &blocks[9]), (grandchild_rx, &blocks[10])] {
        let committed = runtime
            .block_on(async { tokio::time::timeout(Duration::from_secs(30), rx).await })?
            .expect("the block is answered")?;
        assert_eq!(committed, block.hash());
    }

    Ok(())
}

/// A block that was invalidated is not a block that the state has. The state doesn't know it, and
/// refuses a new copy as invalidated, not as a duplicate. After the block is reconsidered, the
/// state knows it again. A block that was queued above it then commits, and a request that waited
/// for one of its outputs is answered.
#[test]
fn an_invalidated_block_is_not_known_until_it_is_reconsidered() -> Result<()> {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let blocks: Vec<Arc<Block>> = network
        .blockchain_map()
        .range(0..=10)
        .map(|(_height, bytes)| bytes.zcash_deserialize_into().map(Arc::new))
        .collect::<Result<_, _>>()?;
    let invalidated = blocks[9].hash();

    let runtime = Runtime::new()?;
    let (mut state, _, _, _) = runtime.block_on(StateService::new(
        Config::ephemeral(),
        &network,
        Height(7),
        0,
    ));

    for block in &blocks[..=7] {
        state
            .queue_and_commit_to_finalized_state(CheckpointVerifiedBlock::from(block.clone()))
            .blocking_recv()
            .expect("write task responds")
            .expect("checkpoint verified block commits");
    }
    let commit = |state: &mut StateService, height: usize| {
        let rx =
            state.queue_and_commit_to_non_finalized_state(blocks[height].clone().prepare(), None);
        runtime
            .block_on(async { tokio::time::timeout(Duration::from_secs(30), rx).await })
            .expect("the block is answered in time")
            .expect("the block is answered")
    };
    let call = |state: &mut StateService, request: Request| {
        runtime
            .block_on(async { state.ready().await?.call(request).await })
            .expect("the state answers")
    };
    let is_known = |state: &mut StateService| match call(state, Request::KnownBlock(invalidated)) {
        Response::KnownBlock(location) => location.is_some(),
        response => panic!("unexpected response to KnownBlock: {response:?}"),
    };

    assert_eq!(commit(&mut state, 8)?, blocks[8].hash());
    assert_eq!(commit(&mut state, 9)?, invalidated);
    assert!(is_known(&mut state));

    call(&mut state, Request::InvalidateBlock(invalidated));
    assert!(
        !is_known(&mut state),
        "no chain of the state has an invalidated block"
    );
    let error = commit(&mut state, 9).expect_err("an invalidated block is refused");
    assert!(
        matches!(
            error.inner(),
            CommitBlockError::ValidateContextError(error)
                if matches!(**error, ValidateContextError::BlockPreviouslyInvalidated { .. })
        ),
        "{error:?}"
    );
    assert!(!is_known(&mut state), "a refused block is not known either");

    // A block above the invalidated block waits for it, and so does a request for its output.
    let mut child_rx =
        state.queue_and_commit_to_non_finalized_state(blocks[10].clone().prepare(), None);
    let outpoint = transparent::OutPoint::from_usize(blocks[9].transactions[0].hash(), 0);
    runtime
        .block_on(async { state.ready().await.map(|_state| ()) })
        .expect("the state is ready");
    let mut utxo = {
        let _runtime = runtime.enter();
        state.call(Request::AwaitUtxo(outpoint))
    };
    runtime.block_on(async {
        // The request looks in the chains before it waits.
        let waits = tokio::time::timeout(Duration::from_millis(500), &mut utxo).await;
        assert!(waits.is_err(), "no chain has the output: {waits:?}");
    });
    assert!(
        child_rx.try_recv().is_err(),
        "the block waits for its parent"
    );

    call(&mut state, Request::ReconsiderBlock(invalidated));
    assert!(is_known(&mut state));
    runtime.block_on(async {
        let utxo = tokio::time::timeout(Duration::from_secs(30), &mut utxo).await;
        assert!(
            matches!(utxo, Ok(Ok(Response::Utxo(_)))),
            "the waiting request is answered: {utxo:?}"
        );
        let committed = tokio::time::timeout(Duration::from_secs(30), &mut child_rx)
            .await
            .expect("the block is answered in time")
            .expect("the block is answered");
        assert_eq!(
            committed.expect("a block that waited for a reconsidered block commits"),
            blocks[10].hash()
        );
    });

    Ok(())
}

/// A same-hash replacement must commit its own body, not the first caller's authorizing data.
#[test]
fn queued_replacement_commits_its_own_body() -> Result<()> {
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
                    let forged = coinbase_authorization_twin(&honest.block);
                    assert_eq!(forged.hash(), honest.hash);
                    assert_eq!(forged.transactions[0].hash(), honest.block.transactions[0].hash());
                    assert_ne!(forged.auth_data_root(), honest.block.auth_data_root());

                    // Both bodies reach the queue before their missing parent arrives.
                    let forged_received = Instant::now();
                    let mut forged = forged.prepare();
                    forged.received_time = Some(forged_received);
                    let mut honest = honest;
                    honest.received_time = Some(forged_received + Duration::from_secs(1));
                    let forged_rx = state.queue_and_commit_to_non_finalized_state(forged, None);
                    let honest_rx = state.queue_and_commit_to_non_finalized_state(honest.clone(), None);
                    assert!(state.non_finalized_state_queued_blocks.has(honest.hash));

                    let replaced = forged_rx
                        .await
                        .expect("state responds")
                        .expect_err("the older caller is replaced");
                    assert_eq!(
                        replaced.inner(),
                        &CommitBlockError::new_duplicate(
                            Some(honest.hash.into()),
                            crate::KnownBlock::Queue,
                        ),
                    );

                    state
                        .queue_and_commit_to_non_finalized_state(parent, None)
                        .await
                        .expect("write task responds")
                        .expect("valid parent commits");
                    assert_eq!(
                        honest_rx
                            .await
                            .expect("write task responds")
                            .expect("honest replacement commits"),
                        honest.hash,
                    );
                    let non_finalized_state = state.read_service.latest_non_finalized_state();
                    let tip = non_finalized_state
                        .best_tip_block()
                        .expect("the replacement is committed");
                    assert_eq!(tip.block, honest.block);
                    // Blocks with the same hash compare equal, so also compare their authorizing data.
                    assert_eq!(tip.block.auth_data_root(), honest.block.auth_data_root());
                    assert_eq!(
                        tip.received_time, honest.received_time,
                        "a different body doesn't take the replaced body's receipt time",
                    );
                })
                .await
                .expect("queued replacement completes before the timeout");
            });
        }
    );

    Ok(())
}

/// A same-hash replacement must commit its own body, not the first caller's authorizing data.
#[test]
fn queued_forged_replacement_fails_and_scores_only_forger() -> Result<()> {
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
                    let forged = coinbase_authorization_twin(&honest.block);
                    assert_eq!(forged.hash(), honest.hash);
                    assert_eq!(forged.transactions[0].hash(), honest.block.transactions[0].hash());
                    assert_ne!(forged.auth_data_root(), honest.block.auth_data_root());

                    // The honest body is queued first, the forged one replaces it.
                    let honest_rx = state.queue_and_commit_to_non_finalized_state(honest.clone(), None);
                    let forged_rx = state.queue_and_commit_to_non_finalized_state(forged.prepare(), None);

                    let replaced = honest_rx.await.expect("state responds").expect_err("replaced");
                    assert!(replaced.inner().is_duplicate_request());
                    assert_eq!(replaced.inner().misbehavior_score(), 0);

                    state
                        .queue_and_commit_to_non_finalized_state(parent, None)
                        .await
                        .expect("write task responds")
                        .expect("valid parent commits");
                    let forged_err = forged_rx.await.expect("write task responds").expect_err("forged fails");
                    assert_eq!(forged_err.inner().misbehavior_score(), 100);
                    assert!(!state.non_finalized_state_queued_blocks.has(honest.hash));
                    assert_ne!(
                        state.read_service.latest_non_finalized_state().best_tip_block().map(|b| b.hash),
                        Some(honest.hash),
                    );
                })
                .await
                .expect("queued replacement completes before the timeout");
            });
        }
    );

    Ok(())
}

/// A request for a hash already sent to the write task gets its own duplicate error and does not
/// take over another request's response channel.
#[tokio::test]
async fn write_channel_duplicate_keeps_its_own_channel() {
    let _init_guard = zebra_test::init();
    let (mut state, _, _, _) =
        StateService::new(Config::ephemeral(), &Network::Mainnet, Height::MAX, 0).await;

    let blocks: Vec<SemanticallyVerifiedBlock> = zebra_test::vectors::MAINNET_BLOCKS
        .range(2..=3)
        .map(|(_, bytes)| {
            let block: Arc<Block> = bytes.zcash_deserialize_into().unwrap();
            block.prepare()
        })
        .collect();

    // Block 3 is queued behind block 2, which has been sent to the write task.
    let mut queued_rx = state.queue_and_commit_to_non_finalized_state(blocks[1].clone(), None);
    state.non_finalized_block_write_sent_hashes.add(&blocks[0]);

    let duplicate = state
        .queue_and_commit_to_non_finalized_state(blocks[0].clone(), None)
        .await
        .expect("state responds")
        .expect_err("the hash was already sent to the write task");
    assert_eq!(
        duplicate.inner(),
        &CommitBlockError::new_duplicate(
            Some(blocks[0].hash.into()),
            crate::KnownBlock::WriteChannel,
        ),
    );

    assert!(
        matches!(
            queued_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ),
        "the queued request keeps waiting on its own channel"
    );
    assert!(state.non_finalized_state_queued_blocks.has(blocks[1].hash));
    assert!(!state.non_finalized_state_queued_blocks.has(blocks[0].hash));
}

/// Another copy of a queued body keeps the receipt time of its first copy, so an equal-work
/// sibling received between the two copies doesn't win `Chain::cmp`'s first-received tie-break.
#[tokio::test]
async fn queued_identical_replacement_keeps_earliest_receipt_time() {
    let _init_guard = zebra_test::init();

    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_3_BYTES
        .zcash_deserialize_into()
        .unwrap();
    let first_received = Instant::now();
    let later = first_received + Duration::from_secs(1);

    // Each copy is `(first copy's receipt time, second copy's, the queued block's)`.
    // Unstamped blocks count as received before any stamped block.
    for (first, second, expected) in [
        (Some(first_received), Some(later), Some(first_received)),
        (Some(later), Some(first_received), Some(first_received)),
        (None, Some(later), None),
    ] {
        let (mut state, _, _, _) =
            StateService::new(Config::ephemeral(), &Network::Mainnet, Height::MAX, 0).await;

        let mut first_copy = block.clone().prepare();
        first_copy.received_time = first;
        let mut second_copy = block.clone().prepare();
        second_copy.received_time = second;

        // The second copy solves a validated proposal. It waits for its parent, so the queue
        // doesn't keep the proposal's validation result.
        let contextual =
            crate::ContextuallyVerifiedBlock::test_with_zero_spent_utxos(second_copy.clone());
        let first_rx = state.queue_and_commit_to_non_finalized_state(first_copy, None);
        let mut second_rx =
            state.queue_and_commit_to_non_finalized_state(second_copy, Some(Box::new(contextual)));

        assert!(first_rx
            .await
            .expect("state responds")
            .expect_err("the older caller is replaced")
            .inner()
            .is_duplicate_request());
        assert!(
            matches!(
                second_rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ),
            "the newer caller keeps waiting on its own channel"
        );

        let (queued, _rsp_tx, contextual) = state
            .non_finalized_state_queued_blocks
            .remove_queued(&block.hash())
            .expect("the second copy is queued");
        assert_eq!(queued.received_time, expected);
        assert!(
            contextual.is_none(),
            "a block that waits for its parent is validated as usual"
        );
    }
}

/// Address RPCs combine transparent and post-quantum answers only when their tips match, so every
/// address read has to report the tip of the state.
#[tokio::test(flavor = "multi_thread")]
async fn every_address_read_reports_the_best_tip() {
    use std::collections::HashSet;

    use zebra_chain::parameters::NetworkKind;

    use crate::{tests::setup::pq_lock, ReadResponse};

    let _init_guard = zebra_test::init();

    let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
        .range(0..=2)
        .map(|(_, bytes)| bytes.zcash_deserialize_into().expect("valid block"))
        .collect();
    let expected = Some((Height(2), blocks[2].hash()));
    let (_state, read_state, _, _) = populated_state(blocks, &Network::Mainnet).await;

    let addresses = HashSet::from([transparent::Address::from_pub_key_hash(
        NetworkKind::Mainnet,
        [1; 20],
    )]);
    let keys = HashSet::from([pq_lock(1)]);
    let height_range = Height(0)..=Height::MAX;

    for request in [
        ReadRequest::AddressBalance(addresses.clone()),
        ReadRequest::TransactionIdsByAddresses {
            addresses: addresses.clone(),
            height_range: height_range.clone(),
            max_entries: None,
        },
        ReadRequest::UtxosByAddresses {
            addresses,
            height_range: height_range.clone(),
            max_entries: None,
        },
        ReadRequest::PqKeyBalance(keys.clone()),
        ReadRequest::TransactionIdsByPqKeys {
            keys: keys.clone(),
            height_range: height_range.clone(),
            max_entries: None,
        },
        ReadRequest::UtxosByPqKeys {
            keys,
            height_range,
            max_entries: None,
        },
    ] {
        let name = request.variant_name();
        let response = read_state
            .clone()
            .oneshot(request)
            .await
            .expect("the read succeeds");
        let tip = match response {
            ReadResponse::AddressBalance { tip, .. }
            | ReadResponse::AddressesTransactionIds { tip, .. }
            | ReadResponse::PqKeyBalance { tip, .. }
            | ReadResponse::PqKeysTransactionIds { tip, .. } => tip,
            ReadResponse::AddressUtxos(utxos) => *utxos.last_height_and_hash(),
            ReadResponse::PqKeyUtxos(utxos) => *utxos.last_height_and_hash(),
            response => panic!("unexpected response to {name}: {response:?}"),
        };
        assert_eq!(tip, expected, "{name}");
    }
}

/// `ReadRequest::AddressBalance` must re-sample the service's published best chain on each
/// attempt, so a stale fork is replaced by the chain published during the retry.
#[test]
fn address_balance_uses_the_chain_published_during_retry() {
    use std::{
        collections::HashSet,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use zebra_chain::parameters::{Network::Mainnet, NetworkKind};

    use crate::{
        service::{
            finalized_state::FinalizedState, non_finalized_state::NonFinalizedState,
            watch_receiver::WatchReceiver,
        },
        tests::setup::new_state_with_mainnet_genesis,
        ReadResponse, ReadStateService,
    };

    let _init_guard = zebra_test::init();

    fn mainnet_block(height: u32) -> Arc<Block> {
        zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS[&height]
            .zcash_deserialize_into()
            .expect("mainnet test vector block should deserialize")
    }

    // A copy of `block` with a different hash and coinbase output address.
    fn make_rival_block(
        block: &Block,
        rival_address: transparent::Address,
        previous_block_hash: Option<block::Hash>,
    ) -> Arc<Block> {
        let mut rival = block.clone();
        let header = Arc::make_mut(&mut rival.header);
        header.nonce.0[0] ^= 0xff;
        if let Some(prev_hash) = previous_block_hash {
            header.previous_block_hash = prev_hash;
        }

        let coinbase = Arc::make_mut(&mut rival.transactions[0]);
        let mut outputs = coinbase.outputs().to_vec();
        outputs[1].lock_script = rival_address.script();
        coinbase.set_outputs(outputs);

        Arc::new(rival)
    }

    let commit_finalized = |state: &mut FinalizedState, block: Arc<Block>| {
        state
            .commit_finalized_direct(CheckpointVerifiedBlock::from(block).into(), None, "test")
            .expect("finalized commit should succeed");
    };

    let (mut finalized_state, mut stale_non_finalized, _genesis) = new_state_with_mainnet_genesis();
    for height in 1..=5 {
        commit_finalized(&mut finalized_state, mainnet_block(height));
    }

    // The published chain starts as a fork that the finalized state then abandons.
    let block_6 = mainnet_block(6);
    let block_7 = mainnet_block(7);
    stale_non_finalized
        .commit_new_chain(block_6.clone().prepare(), &finalized_state.db)
        .expect("block 6 commit should succeed");
    stale_non_finalized
        .commit_block(block_7.clone().prepare(), &finalized_state.db)
        .expect("block 7 commit should succeed");

    let rival_addr = transparent::Address::from_pub_key_hash(NetworkKind::Mainnet, [9; 20]);
    let rival_6 = make_rival_block(&block_6, rival_addr, None);
    let rival_6_hash = rival_6.hash();
    let rival_6_value = u64::from(rival_6.transactions[0].outputs()[1].value);
    commit_finalized(&mut finalized_state, rival_6);

    // The replacement chain extends the finalized rival block.
    let rival_7 = make_rival_block(&block_7, rival_addr, Some(rival_6_hash));
    let rival_7_hash = rival_7.hash();
    let rival_7_value = u64::from(rival_7.transactions[0].outputs()[1].value);
    let mut replacement_non_finalized = NonFinalizedState::new(&Mainnet);
    replacement_non_finalized
        .commit_new_chain(rival_7.prepare(), &finalized_state.db)
        .expect("rival block 7 commit should succeed");

    let (sender, receiver) = tokio::sync::watch::channel(stale_non_finalized);
    let service = ReadStateService::new(&finalized_state, None, WatchReceiver::new(receiver));

    let attempts = AtomicUsize::new(0);
    let response = service
        .address_balance_with(HashSet::from([rival_addr]), |service| {
            // Sample the published chain, then publish the replacement for the next attempt.
            let chain = service.latest_best_chain();
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                sender.send_replace(replacement_non_finalized.clone());
            }
            chain
        })
        .expect("the retry should sample the replacement chain");

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    let ReadResponse::AddressBalance {
        balance,
        received,
        tip,
    } = response
    else {
        panic!("unexpected response: {response:?}");
    };
    assert_eq!(u64::from(balance), rival_6_value + rival_7_value);
    assert_eq!(received, rival_6_value + rival_7_value);
    assert_eq!(tip, Some((Height(7), rival_7_hash)));
}

/// `Request::PreciousBlock` is answered from the database while the block write task is still
/// committing checkpointed blocks, and by the block write task afterwards. Both answers find a
/// finalized block and report an unknown one as [`PreciousError::MissingBlock`], which callers
/// can still downcast to after the state is buffered.
#[tokio::test(flavor = "multi_thread")]
async fn precious_block_request_finds_blocks_in_both_write_phases() {
    let _init_guard = zebra_test::init();
    let (mut state, _, _, _) =
        StateService::new(Config::ephemeral(), &Network::Mainnet, Height::MAX, 0).await;

    let genesis: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES
        .zcash_deserialize_into()
        .unwrap();
    let unknown = block::Hash([0; 32]);
    let is_missing = |error: &BoxError| {
        matches!(
            error.downcast_ref(),
            Some(PreciousError::MissingBlock(hash)) if *hash == unknown
        )
    };

    state
        .ready()
        .await
        .unwrap()
        .call(Request::CommitCheckpointVerifiedBlock(
            CheckpointVerifiedBlock::from(genesis.clone()),
        ))
        .await
        .expect("genesis is a valid checkpointed block");

    for is_committing_checkpoints in [true, false] {
        if !is_committing_checkpoints {
            // The block write task now reads the non-finalized channel.
            drop(state.block_write_sender.finalized.take());
        }
        assert_eq!(
            state.block_write_sender.finalized.is_some(),
            is_committing_checkpoints
        );

        let response = state
            .ready()
            .await
            .unwrap()
            .call(Request::PreciousBlock(genesis.hash()))
            .await
            .expect("a finalized block is known");
        assert_eq!(response, Response::Precious(genesis.hash()));

        let error = state
            .ready()
            .await
            .unwrap()
            .call(Request::PreciousBlock(unknown))
            .await
            .expect_err("the block is unknown");
        assert!(is_missing(&error), "unexpected error: {error:?}");
    }

    let state = Buffer::new(BoxService::new(state), 1);
    let error = state
        .oneshot(Request::PreciousBlock(unknown))
        .await
        .expect_err("the block is unknown");
    assert!(is_missing(&error), "unexpected error: {error:?}");
}

/// Regression test for #12642:
/// - `ReadRequest::UsageInfo` returns `cached_size()` on primary (updated by `export_metrics`) and
///   on `ReadOnlySecondary` (updated by `try_catch_up_with_primary`).
/// - `ReadRequest::BestChainNextDifficulty` returns `None` when empty and `Some(...)` once blocks
///   are committed, on both primary and `ReadOnlySecondary`.
#[tokio::test(flavor = "multi_thread")]
async fn read_state_usage_info_and_next_difficulty_on_primary_and_secondary() {
    use tower::ServiceExt as _;

    let _init_guard = zebra_test::init();

    tokio::time::timeout(Duration::from_secs(30), async {
        let cache_dir = tempfile::tempdir().expect("temporary directory is writable");
        let config = Config {
            cache_dir: cache_dir.path().to_path_buf(),
            ephemeral: false,
            ..Config::default()
        };
        let network = Network::Mainnet;

        let (mut primary_state, primary_read_state, _tip, _tip_change) =
            StateService::new(config.clone(), &network, Height::MAX, 0).await;

        // Empty state checks on primary.
        assert_eq!(
            primary_read_state
                .clone()
                .oneshot(ReadRequest::UsageInfo)
                .await
                .unwrap(),
            crate::ReadResponse::UsageInfo(0)
        );
        assert_eq!(
            primary_read_state
                .clone()
                .oneshot(ReadRequest::BestChainNextDifficulty)
                .await
                .unwrap(),
            crate::ReadResponse::BestChainNextDifficulty(None)
        );

        // Wait until the startup format task writes the version file before opening a secondary.
        while crate::state_database_format_version_on_disk(&config, &network)
            .unwrap()
            .is_none()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let (secondary_read_state, secondary_db, _non_finalized_sender) =
            super::init_read_only(config.clone(), &network)
                .expect("read-only secondary opens against primary database");

        assert_eq!(
            secondary_read_state
                .clone()
                .oneshot(ReadRequest::UsageInfo)
                .await
                .unwrap(),
            crate::ReadResponse::UsageInfo(0)
        );
        assert_eq!(
            secondary_read_state
                .clone()
                .oneshot(ReadRequest::BestChainNextDifficulty)
                .await
                .unwrap(),
            crate::ReadResponse::BestChainNextDifficulty(None)
        );

        // Commit blocks to the primary and flush SST files to disk.
        let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
            .range(0..=10)
            .map(|(_, bytes)| bytes.zcash_deserialize_into().unwrap())
            .collect();
        for block in blocks {
            primary_state
                .ready()
                .await
                .unwrap()
                .call(Request::CommitCheckpointVerifiedBlock(
                    CheckpointVerifiedBlock::from(block),
                ))
                .await
                .unwrap();
        }
        for cf_name in ["hash_by_height", "block_header_by_height", "tx_by_loc"] {
            let cf = primary_read_state
                .db()
                .db()
                .cf_handle(cf_name)
                .expect("committed block column family exists");
            primary_read_state
                .db()
                .db()
                .flush_cf(&cf)
                .expect("primary column family flush succeeds");
        }

        let live_primary_size = primary_read_state.db().size();
        assert!(
            live_primary_size > 0,
            "flushing committed blocks must produce non-zero SST size"
        );

        // Trigger metrics export on primary to refresh `cached_size`.
        primary_read_state.db().export_metrics();
        assert_eq!(
            primary_read_state
                .clone()
                .oneshot(ReadRequest::UsageInfo)
                .await
                .unwrap(),
            crate::ReadResponse::UsageInfo(live_primary_size)
        );

        // Secondary UsageInfo stays at 0 until `try_catch_up_with_primary`, then updates to live size.
        assert_eq!(
            secondary_read_state
                .clone()
                .oneshot(ReadRequest::UsageInfo)
                .await
                .unwrap(),
            crate::ReadResponse::UsageInfo(0)
        );
        secondary_db
            .spawn_try_catch_up_with_primary()
            .await
            .expect("secondary catch-up succeeds");

        let live_secondary_size = secondary_db.size();
        assert_eq!(live_secondary_size, live_primary_size);
        assert_eq!(
            secondary_read_state
                .clone()
                .oneshot(ReadRequest::UsageInfo)
                .await
                .unwrap(),
            crate::ReadResponse::UsageInfo(live_secondary_size)
        );

        // BestChainNextDifficulty matches ChainInfo's expected_difficulty on Mainnet.
        let crate::ReadResponse::ChainInfo(chain_info) = primary_read_state
            .clone()
            .oneshot(ReadRequest::ChainInfo)
            .await
            .unwrap()
        else {
            panic!("expected ChainInfo");
        };
        let expected_difficulty = Some(chain_info.expected_difficulty);
        assert_eq!(
            primary_read_state
                .clone()
                .oneshot(ReadRequest::BestChainNextDifficulty)
                .await
                .unwrap(),
            crate::ReadResponse::BestChainNextDifficulty(expected_difficulty)
        );
        assert_eq!(
            secondary_read_state
                .clone()
                .oneshot(ReadRequest::BestChainNextDifficulty)
                .await
                .unwrap(),
            crate::ReadResponse::BestChainNextDifficulty(expected_difficulty)
        );
    })
    .await
    .expect("test must complete before timeout");
}
