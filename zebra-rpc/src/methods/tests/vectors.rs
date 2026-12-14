//! Fixed test vectors for RPC methods.

use std::{
    net::SocketAddr,
    str::FromStr,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
        Arc,
    },
};

use futures::FutureExt;
use tower::buffer::Buffer;

use zcash_address::{ToAddress, ZcashAddress};
use zcash_keys::address::Address;
use zcash_protocol::consensus::NetworkType;
use zcash_transparent::{address::TransparentAddress, builder::NoPqKeys};

use zebra_chain::{
    amount::{Amount, NonNegative},
    block::{Block, Hash, MAX_BLOCK_BYTES, ZCASH_BLOCK_VERSION},
    block_info::BlockInfo,
    chain_sync_status::MockSyncStatus,
    chain_tip::{mock::MockChainTip, NoChainTip},
    history_tree::HistoryTree,
    parameters::{
        subsidy::FundingStreamReceiver,
        test_networks,
        testnet::{self, Parameters},
        Network::*,
        NetworkKind,
    },
    serialization::{DateTime32, Duration32, ZcashDeserializeInto, ZcashSerialize},
    transaction::{zip317, UnminedTxId, VerifiedUnminedTx},
    work::difficulty::{CompactDifficulty, ExpandedDifficulty, U256},
};
use zebra_consensus::MAX_BLOCK_SIGOPS;
use zebra_network::{
    address_book_peers::MockAddressBookPeers,
    types::{MetaAddr, PeerServices},
    AddressBookReader, PeerSocketAddr,
};
use zebra_node_services::BoxError;
use zebra_state::{
    GetBlockTemplateChainInfo, IntoDisk, LatestChainTip, ReadRequest, ReadResponse,
    ReadStateService,
};
use zebra_test::mock_service::MockService;

use crate::methods::{
    hex_data::HexData,
    tests::utils::fake_history_tree,
    types::get_block_template::{
        constants::{CAPABILITIES_FIELD, NONCE_RANGE_FIELD},
        CoinbaseCache, GetBlockTemplateRequestMode,
    },
    types::node_address::GetNodeAddressesResponse,
    types::transaction::Input,
};

use super::super::*;

use config::mining;
use types::long_poll::LONG_POLL_ID_LENGTH;

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getinfo() {
    let _init_guard = zebra_test::init();

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    let getinfo_future = tokio::spawn(async move { rpc.get_info().await });

    // Make the mock service respond with
    let response_handler = read_state
        .expect_request(zebra_state::ReadRequest::ChainInfo)
        .await;
    response_handler.respond(zebra_state::ReadResponse::ChainInfo(
        GetBlockTemplateChainInfo {
            tip_hash: Mainnet.genesis_hash(),
            tip_height: Height::MIN,
            chain_history_root: HistoryTree::default().hash(),
            expected_difficulty: Default::default(),
            cur_time: zebra_chain::serialization::DateTime32::now(),
            min_time: zebra_chain::serialization::DateTime32::now(),
            max_time: zebra_chain::serialization::DateTime32::now(),
            chain_value_pools: Default::default(),
        },
    ));

    let get_info = getinfo_future
        .await
        .expect("getinfo future should not panic")
        .expect("getinfo future should not return an error");

    // make sure there is a `build` field in the response,
    // and that is equal to the provided string, with an added 'v' version prefix.
    assert_eq!(get_info.build, "v0.0.1");

    // make sure there is a `subversion` field,
    // and that is equal to the Zebra user agent.
    assert_eq!(get_info.subversion, "RPC test".to_string());

    mempool.expect_no_requests().await;
    read_state.expect_no_requests().await;

    // The queue task should continue without errors or panics
    let rpc_tx_queue_task_result = rpc_tx_queue.now_or_never();
    assert!(rpc_tx_queue_task_result.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getdeprecationinfo() {
    let _init_guard = zebra_test::init();

    let mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // Without a configured end of support height, `end_of_service` is not present.
    let deprecation_info = rpc
        .get_deprecation_info()
        .await
        .expect("getdeprecationinfo should succeed");
    assert_eq!(deprecation_info.end_of_service, None);

    // This node has no tip, so the estimate counts the blocks remaining after the highest
    // compiled-in checkpoint, not after genesis. Place the end of support after it, so the
    // test doesn't fail when the checkpoints are updated.
    let checkpoint_height = Mainnet.checkpoint_list().max_height();
    let end_of_support_height = checkpoint_height.0 + 20_000;
    let rpc = rpc.with_end_of_support_height(Some(Height(end_of_support_height)));
    let end_of_service = rpc
        .get_deprecation_info()
        .await
        .expect("getdeprecationinfo should succeed")
        .end_of_service
        .expect("end_of_service should be present when an end of support height is set");

    assert_eq!(end_of_service.block_height, end_of_support_height);
    let remaining_blocks = i64::from(end_of_support_height - checkpoint_height.0);
    let expected_offset = remaining_blocks * 75 - 24 * 60 * 60;
    assert!(end_of_service.estimated_time > Utc::now().timestamp());
    assert!(end_of_service.estimated_time <= Utc::now().timestamp() + expected_offset);
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getdeprecationinfo_estimates_time_from_tip_with_safety_margin() {
    let _init_guard = zebra_test::init();

    let mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    let (latest_chain_tip, latest_chain_tip_sender) = MockChainTip::new();
    let tip_height = Height(3_000_000);
    latest_chain_tip_sender.send_best_tip_height(tip_height);

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        latest_chain_tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    let end_of_support_height = Height(3_100_000);
    let rpc = rpc.with_end_of_support_height(Some(end_of_support_height));

    // Both heights are after Blossom and before NU7, so every remaining block is expected to
    // take 75 seconds, and the estimate is reported 24 hours early.
    let remaining_blocks = i64::from(end_of_support_height.0 - tip_height.0);
    let expected_offset = remaining_blocks * 75 - 24 * 60 * 60;

    let before = Utc::now().timestamp();
    let end_of_service = rpc
        .get_deprecation_info()
        .await
        .expect("getdeprecationinfo should succeed")
        .end_of_service
        .expect("end_of_service should be present when an end of support height is set");
    let after = Utc::now().timestamp();

    assert_eq!(end_of_service.block_height, end_of_support_height.0);
    assert!(end_of_service.estimated_time >= before + expected_offset);
    assert!(end_of_service.estimated_time <= after + expected_offset);
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getdeprecationinfo_omits_end_of_service_off_mainnet() {
    let _init_guard = zebra_test::init();

    let mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _rpc_tx_queue) = RpcImpl::new(
        Network::new_default_testnet(),
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // Even if an end of support height is configured, `end_of_service` is only reported on
    // Mainnet, matching zcashd and the RPC documentation.
    let rpc = rpc.with_end_of_support_height(Some(Height(100)));
    let deprecation_info = rpc
        .get_deprecation_info()
        .await
        .expect("getdeprecationinfo should succeed");
    assert_eq!(deprecation_info.end_of_service, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getdeprecationinfo_estimated_time_is_never_negative() {
    let _init_guard = zebra_test::init();

    let mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    // A tip so far past the end of support height that an unclamped estimate would be negative.
    let (latest_chain_tip, latest_chain_tip_sender) = MockChainTip::new();
    latest_chain_tip_sender.send_best_tip_height(Height::MAX);

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        latest_chain_tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );
    let rpc = rpc.with_end_of_support_height(Some(Height(1)));

    let end_of_service = rpc
        .get_deprecation_info()
        .await
        .expect("getdeprecationinfo should succeed")
        .end_of_service
        .expect("end_of_service should be present when an end of support height is set");

    assert_eq!(end_of_service.block_height, 1);
    // The estimate is clamped to zero instead of going negative.
    assert_eq!(end_of_service.estimated_time, 0);
}

// Helper function that returns the nonce, final sapling root and
// block commitments of a given Block.
async fn get_block_data(
    read_state: &ReadStateService,
    block: Arc<Block>,
    height: usize,
    prev_block_info: Option<BlockInfo>,
) -> (
    [u8; 32],
    [u8; 32],
    [u8; 32],
    Option<BlockInfo>,
    Option<ValueBalance<NegativeAllowed>>,
) {
    let zebra_state::ReadResponse::SaplingTree(sapling_tree) = read_state
        .clone()
        .oneshot(zebra_state::ReadRequest::SaplingTree(HashOrHeight::Height(
            (height as u32).try_into().unwrap(),
        )))
        .await
        .expect("should have sapling tree for block hash")
    else {
        panic!("unexpected response to SaplingTree request")
    };

    let mut expected_nonce = *block.header.nonce;
    expected_nonce.reverse();
    let sapling_tree = sapling_tree.expect("should always have sapling root");
    let expected_final_sapling_root: [u8; 32] = if sapling_tree.position().is_some() {
        let mut root: [u8; 32] = sapling_tree.root().into();
        root.reverse();
        root
    } else {
        [0; 32]
    };

    let expected_block_commitments = match block
        .commitment(&Mainnet)
        .expect("Unexpected failure while parsing the blockcommitments field in get_block_data")
    {
        Commitment::PreSaplingReserved(bytes) => bytes,
        Commitment::FinalSaplingRoot(_) => expected_final_sapling_root,
        Commitment::ChainHistoryActivationReserved => [0; 32],
        Commitment::ChainHistoryRoot(root) => root.bytes_in_display_order(),
        Commitment::ChainHistoryBlockTxAuthCommitment(hash) => hash.bytes_in_display_order(),
    };

    let zebra_state::ReadResponse::BlockInfo(block_info) = read_state
        .clone()
        .oneshot(zebra_state::ReadRequest::BlockInfo(HashOrHeight::Height(
            (height as u32).try_into().unwrap(),
        )))
        .await
        .expect("should have block info for block hash")
    else {
        panic!("unexpected response to BlockInfo request")
    };

    let delta = block_info.as_ref().and_then(|d| {
        let value_pools = d.value_pools().constrain::<NegativeAllowed>().ok()?;
        let prev_value_pools = prev_block_info
            .map(|d| d.value_pools().constrain::<NegativeAllowed>())
            .unwrap_or(Ok(ValueBalance::<NegativeAllowed>::zero()))
            .ok()?;
        (value_pools - prev_value_pools).ok()
    });

    (
        expected_nonce,
        expected_final_sapling_root,
        expected_block_commitments,
        block_info,
        delta,
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getblock_rejects_incomplete_stored_bodies() {
    use zebra_state::{BlockReadError, DiskWriteBatch, TransactionLocation, WriteDisk};

    let _init_guard = zebra_test::init();
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
            .values()
            .take(2)
            .map(|bytes| bytes.zcash_deserialize_into().unwrap())
            .collect();
        let block = blocks.last().unwrap().clone();
        let height = block.coinbase_height().unwrap();
        let unknown_height = height.next().unwrap();
        let (state, read_state, tip, _) =
            zebra_state::populated_state_with_debug(blocks, &Mainnet, true).await;
        let mut batch = DiskWriteBatch::new();
        batch.zs_delete_range(
            &read_state.db().cf_handle("tx_by_loc").unwrap(),
            TransactionLocation::min_for_height(height),
            TransactionLocation::min_for_height(height.next().unwrap()),
        );
        read_state.db().write_batch(batch).unwrap();

        let mempool = tower::service_fn(|_req: mempool::Request| async {
            Ok::<_, BoxError>(mempool::Response::Transactions(vec![]))
        });
        let (_tx, rx) = tokio::sync::watch::channel(None);
        let (rpc, rpc_tx_queue) = RpcImpl::new(
            Mainnet,
            Default::default(),
            Default::default(),
            "0.0.1",
            "RPC test",
            Buffer::new(mempool, 1),
            Buffer::new(state, 1),
            Buffer::new(read_state, 1),
            MockService::build().for_unit_tests(),
            MockSyncStatus::default(),
            tip,
            MockAddressBookPeers::default(),
            rx,
            None,
        );
        let expected = BlockReadError::BlockBodyUnavailable { height }.to_string();
        for verbosity in [0, 2, 3] {
            for query in [height.0.to_string(), block.hash().to_string()] {
                let error = rpc.get_block(query, Some(verbosity)).await.unwrap_err();
                assert_eq!(error.code(), -1);
                assert_eq!(error.message(), expected);
            }
        }
        let raw_tx_queries = block.transactions.iter().flat_map(|tx| {
            let tx_hash = tx.hash().to_string();
            [None, Some(block.hash().to_string())]
                .into_iter()
                .map(move |block_hash| (tx_hash.clone(), block_hash))
        });
        for (tx_hash, block_hash) in raw_tx_queries {
            let error = rpc
                .get_raw_transaction(tx_hash, Some(0), block_hash)
                .await
                .unwrap_err();
            assert_eq!(error.code(), -1);
            assert_eq!(error.message(), expected);
        }
        let error = rpc
            .get_block(unknown_height.0.to_string(), Some(0))
            .await
            .unwrap_err();
        assert_eq!(error.message(), "Block not found");
        rpc_tx_queue.abort();
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getblock() {
    let _init_guard = zebra_test::init();

    // Create a continuous chain of mainnet blocks from genesis
    let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
        .values()
        .map(|block_bytes| block_bytes.zcash_deserialize_into().unwrap())
        .collect();

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    // Create a populated state service
    let (state, read_state, tip, _) = zebra_state::populated_state(blocks.clone(), &Mainnet).await;

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // Make height calls with verbosity=0 and check response
    for (i, block) in blocks.iter().enumerate() {
        let expected_result = GetBlockResponse::Raw(block.clone().into());

        let get_block = rpc
            .get_block(i.to_string(), Some(0u8))
            .await
            .expect("We should have a GetBlock struct");

        assert_eq!(get_block, expected_result);

        let get_block = rpc
            .get_block(block.hash().to_string(), Some(0u8))
            .await
            .expect("We should have a GetBlock struct");

        assert_eq!(get_block, expected_result);
    }

    // Make hash calls with verbosity=0 and check response
    for (i, block) in blocks.iter().enumerate() {
        let expected_result = GetBlockResponse::Raw(block.clone().into());

        let get_block = rpc
            .get_block(blocks[i].hash().to_string(), Some(0u8))
            .await
            .expect("We should have a GetBlock struct");

        assert_eq!(get_block, expected_result);

        let get_block = rpc
            .get_block(block.hash().to_string(), Some(0u8))
            .await
            .expect("We should have a GetBlock struct");

        assert_eq!(get_block, expected_result);
    }

    // Test negative heights: -1 should return block 10, -2 block 9, etc.
    for neg_height in (-10..=-1).rev() {
        // Convert negative height to corresponding index
        let index = (neg_height + (blocks.len() as i32)) as usize;

        let expected_result = GetBlockResponse::Raw(blocks[index].clone().into());

        let get_block = rpc
            .get_block(neg_height.to_string(), Some(0u8))
            .await
            .expect("We should have a GetBlock struct");

        assert_eq!(get_block, expected_result);
    }

    // Create empty note commitment tree information.
    let sapling = SaplingTrees { size: 0 };
    let orchard = OrchardTrees { size: 0 };
    let ironwood = IronwoodTrees { size: 0 };
    let trees = GetBlockTrees {
        sapling,
        orchard,
        ironwood,
    };

    // Make height calls with verbosity=1 and check response
    let mut prev_block_info: Option<BlockInfo> = None;
    for (i, block) in blocks.iter().enumerate() {
        let get_block = rpc
            .get_block(i.to_string(), Some(1u8))
            .await
            .expect("We should have a GetBlock struct");

        let (
            expected_nonce,
            expected_final_sapling_root,
            expected_block_commitments,
            block_info,
            delta,
        ) = get_block_data(&read_state, block.clone(), i, prev_block_info).await;
        prev_block_info = block_info.clone();

        assert_eq!(
            get_block,
            GetBlockResponse::Object(Box::new(BlockObject {
                hash: block.hash(),
                confirmations: (blocks.len() - i).try_into().expect("valid i64"),
                height: Some(Height(i.try_into().expect("valid u32"))),
                time: Some(block.header.time.timestamp()),
                n_tx: block.transactions.len(),
                tx: block
                    .transactions
                    .iter()
                    .map(|tx| GetBlockTransaction::Hash(tx.hash()))
                    .collect(),
                trees,
                size: Some(block.zcash_serialized_size() as i64),
                version: Some(block.header.version),
                merkle_root: Some(block.header.merkle_root),
                block_commitments: Some(expected_block_commitments),
                final_sapling_root: Some(expected_final_sapling_root),
                final_orchard_root: None,
                nonce: Some(expected_nonce),
                bits: Some(block.header.difficulty_threshold),
                difficulty: Some(
                    block
                        .header
                        .difficulty_threshold
                        .relative_to_network(&Mainnet)
                ),
                previous_block_hash: Some(block.header.previous_block_hash),
                next_block_hash: blocks.get(i + 1).map(|b| b.hash()),
                solution: Some(block.header.solution),
                chain_supply: block_info
                    .as_ref()
                    .map(|d| GetBlockchainInfoBalance::chain_supply(*d.value_pools())),
                value_pools: block_info
                    .as_ref()
                    .map(|d| GetBlockchainInfoBalance::value_pools(*d.value_pools(), delta)),
                nsm_value_balance: block_info.as_ref().map(|d| GetBlockchainInfoBalance::nsm(
                    &Mainnet,
                    Height(i.try_into().expect("valid u32")),
                    d.value_pools().nsm_amount(),
                    delta.map(|delta| delta.nsm_amount())
                )),
            }))
        );
    }

    // Make hash calls with verbosity=1 and check response
    let mut prev_block_info: Option<BlockInfo> = None;
    for (i, block) in blocks.iter().enumerate() {
        let get_block = rpc
            .get_block(blocks[i].hash().to_string(), Some(1u8))
            .await
            .expect("We should have a GetBlock struct");

        let (
            expected_nonce,
            expected_final_sapling_root,
            expected_block_commitments,
            block_info,
            delta,
        ) = get_block_data(&read_state, block.clone(), i, prev_block_info).await;
        prev_block_info = block_info.clone();

        assert_eq!(
            get_block,
            GetBlockResponse::Object(Box::new(BlockObject {
                hash: block.hash(),
                confirmations: (blocks.len() - i).try_into().expect("valid i64"),
                height: Some(Height(i.try_into().expect("valid u32"))),
                time: Some(block.header.time.timestamp()),
                n_tx: block.transactions.len(),
                tx: block
                    .transactions
                    .iter()
                    .map(|tx| GetBlockTransaction::Hash(tx.hash()))
                    .collect(),
                trees,
                size: Some(block.zcash_serialized_size() as i64),
                version: Some(block.header.version),
                merkle_root: Some(block.header.merkle_root),
                block_commitments: Some(expected_block_commitments),
                final_sapling_root: Some(expected_final_sapling_root),
                final_orchard_root: None,
                nonce: Some(expected_nonce),
                bits: Some(block.header.difficulty_threshold),
                difficulty: Some(
                    block
                        .header
                        .difficulty_threshold
                        .relative_to_network(&Mainnet)
                ),
                previous_block_hash: Some(block.header.previous_block_hash),
                next_block_hash: blocks.get(i + 1).map(|b| b.hash()),
                solution: Some(block.header.solution),
                chain_supply: block_info
                    .as_ref()
                    .map(|d| GetBlockchainInfoBalance::chain_supply(*d.value_pools())),
                nsm_value_balance: block_info.as_ref().map(|d| GetBlockchainInfoBalance::nsm(
                    &Mainnet,
                    Height(i.try_into().expect("valid u32")),
                    d.value_pools().nsm_amount(),
                    delta.map(|delta| delta.nsm_amount())
                )),
                value_pools: block_info
                    .map(|d| GetBlockchainInfoBalance::value_pools(*d.value_pools(), delta)),
            }))
        );
    }

    // Make height calls with verbosity=2 and check response
    let mut prev_block_info: Option<BlockInfo> = None;
    for (i, block) in blocks.iter().enumerate() {
        let get_block = rpc
            .get_block(i.to_string(), Some(2u8))
            .await
            .expect("We should have a GetBlock struct");

        let (
            expected_nonce,
            expected_final_sapling_root,
            expected_block_commitments,
            block_info,
            delta,
        ) = get_block_data(&read_state, block.clone(), i, prev_block_info).await;
        prev_block_info = block_info.clone();

        // partially compare the expected and actual GetBlock structs
        if let GetBlockResponse::Object(obj) = &get_block {
            let BlockObject {
                hash,
                confirmations,
                height,
                time,
                n_tx,
                tx,
                trees,
                size,
                version,
                merkle_root,
                block_commitments,
                final_sapling_root,
                final_orchard_root,
                nonce,
                bits,
                difficulty,
                previous_block_hash,
                next_block_hash,
                solution,
                chain_supply,
                value_pools,
                nsm_value_balance,
            } = &**obj;
            assert_eq!(hash, &block.hash());
            assert_eq!(confirmations, &((blocks.len() - i) as i64));
            assert_eq!(height, &Some(Height(i.try_into().expect("valid u32"))));
            assert_eq!(time, &Some(block.header.time.timestamp()));
            assert_eq!(*n_tx, block.transactions.len());
            assert_eq!(trees, trees);
            assert_eq!(size, &Some(block.zcash_serialized_size() as i64));
            assert_eq!(version, &Some(block.header.version));
            assert_eq!(merkle_root, &Some(block.header.merkle_root));
            assert_eq!(block_commitments, &Some(expected_block_commitments));
            assert_eq!(final_sapling_root, &Some(expected_final_sapling_root));
            assert_eq!(final_orchard_root, &None);
            assert_eq!(nonce, &Some(expected_nonce));
            assert_eq!(bits, &Some(block.header.difficulty_threshold));
            assert_eq!(
                difficulty,
                &Some(
                    block
                        .header
                        .difficulty_threshold
                        .relative_to_network(&Mainnet)
                )
            );
            assert_eq!(previous_block_hash, &Some(block.header.previous_block_hash));
            assert_eq!(next_block_hash, &blocks.get(i + 1).map(|b| b.hash()));
            assert_eq!(solution, &Some(block.header.solution));
            assert_eq!(
                *chain_supply,
                block_info
                    .as_ref()
                    .map(|d| GetBlockchainInfoBalance::chain_supply(*d.value_pools()))
            );
            assert_eq!(
                *nsm_value_balance,
                block_info.as_ref().map(|d| GetBlockchainInfoBalance::nsm(
                    &Mainnet,
                    Height(i.try_into().expect("valid u32")),
                    d.value_pools().nsm_amount(),
                    delta.map(|delta| delta.nsm_amount())
                ))
            );
            assert_eq!(
                *value_pools,
                block_info.map(|d| GetBlockchainInfoBalance::value_pools(*d.value_pools(), delta))
            );

            for (actual_tx, expected_tx) in tx.iter().zip(block.transactions.iter()) {
                if let GetBlockTransaction::Object(boxed_transaction_object) = actual_tx {
                    let TransactionObject {
                        hex,
                        height,
                        confirmations,
                        ..
                    } = &**boxed_transaction_object; // Dereference the Box
                    assert_eq!(hex, &(*expected_tx).clone().into());
                    assert_eq!(height, &Some(i.try_into().expect("valid u32")));
                    assert_eq!(
                        confirmations,
                        &Some((blocks.len() - i).try_into().expect("valid i64"))
                    );
                }
            }
        } else {
            panic!("Expected GetBlock::Object");
        }
    }

    // Make hash calls with verbosity=2 and check response
    let mut prev_block_info: Option<BlockInfo> = None;
    for (i, block) in blocks.iter().enumerate() {
        let get_block = rpc
            .get_block(blocks[i].hash().to_string(), Some(2u8))
            .await
            .expect("We should have a GetBlock struct");

        let (
            expected_nonce,
            expected_final_sapling_root,
            expected_block_commitments,
            block_info,
            delta,
        ) = get_block_data(&read_state, block.clone(), i, prev_block_info).await;
        prev_block_info = block_info.clone();

        // partially compare the expected and actual GetBlock structs
        if let GetBlockResponse::Object(obj) = &get_block {
            let BlockObject {
                hash,
                confirmations,
                height,
                time,
                n_tx,
                tx,
                trees,
                size,
                version,
                merkle_root,
                block_commitments,
                final_sapling_root,
                final_orchard_root,
                nonce,
                bits,
                difficulty,
                previous_block_hash,
                next_block_hash,
                solution,
                chain_supply,
                value_pools,
                nsm_value_balance,
            } = &**obj;
            assert_eq!(hash, &block.hash());
            assert_eq!(confirmations, &((blocks.len() - i) as i64));
            assert_eq!(height, &Some(Height(i.try_into().expect("valid u32"))));
            assert_eq!(time, &Some(block.header.time.timestamp()));
            assert_eq!(*n_tx, block.transactions.len());
            assert_eq!(trees, trees);
            assert_eq!(size, &Some(block.zcash_serialized_size() as i64));
            assert_eq!(version, &Some(block.header.version));
            assert_eq!(merkle_root, &Some(block.header.merkle_root));
            assert_eq!(block_commitments, &Some(expected_block_commitments));
            assert_eq!(final_sapling_root, &Some(expected_final_sapling_root));
            assert_eq!(final_orchard_root, &None);
            assert_eq!(nonce, &Some(expected_nonce));
            assert_eq!(bits, &Some(block.header.difficulty_threshold));
            assert_eq!(
                difficulty,
                &Some(
                    block
                        .header
                        .difficulty_threshold
                        .relative_to_network(&Mainnet)
                )
            );
            assert_eq!(previous_block_hash, &Some(block.header.previous_block_hash));
            assert_eq!(next_block_hash, &blocks.get(i + 1).map(|b| b.hash()));
            assert_eq!(solution, &Some(block.header.solution));
            assert_eq!(
                *chain_supply,
                block_info
                    .as_ref()
                    .map(|d| GetBlockchainInfoBalance::chain_supply(*d.value_pools()))
            );
            assert_eq!(
                *nsm_value_balance,
                block_info.as_ref().map(|d| GetBlockchainInfoBalance::nsm(
                    &Mainnet,
                    Height(i.try_into().expect("valid u32")),
                    d.value_pools().nsm_amount(),
                    delta.map(|delta| delta.nsm_amount())
                ))
            );
            assert_eq!(
                *value_pools,
                block_info.map(|d| GetBlockchainInfoBalance::value_pools(*d.value_pools(), delta))
            );

            for (actual_tx, expected_tx) in tx.iter().zip(block.transactions.iter()) {
                if let GetBlockTransaction::Object(boxed_transaction_object) = actual_tx {
                    let TransactionObject {
                        hex,
                        height,
                        confirmations,
                        ..
                    } = &**boxed_transaction_object; // Dereference the Box
                    assert_eq!(hex, &(*expected_tx).clone().into());
                    assert_eq!(height, &Some(i.try_into().expect("valid u32")));
                    assert_eq!(
                        confirmations,
                        &Some((blocks.len() - i).try_into().expect("valid i64"))
                    );
                }
            }
        } else {
            panic!("Expected GetBlock::Object");
        }
    }

    // Make height calls with verbosity=3 and check response. These early blocks only contain
    // coinbase transactions, so every transaction must have no fee and its coinbase input must
    // have no prevout.
    for i in 0..blocks.len() {
        let get_block = rpc
            .get_block(i.to_string(), Some(3u8))
            .await
            .expect("We should have a GetBlock struct");

        let GetBlockResponse::Object(obj) = &get_block else {
            panic!("Expected GetBlock::Object");
        };

        for actual_tx in obj.tx.iter() {
            let GetBlockTransaction::Object(tx_object) = actual_tx else {
                panic!("verbosity 3 must return transaction objects");
            };

            // Every transaction in these blocks is a coinbase, so there is no fee and no prevout.
            assert_eq!(tx_object.fee(), None);
            for input in &tx_object.inputs {
                assert!(
                    matches!(input, Input::Coinbase { .. }),
                    "these blocks only contain coinbase inputs",
                );
            }
        }
    }

    // Make height calls with no verbosity (defaults to 1) and check response
    let mut prev_block_info: Option<BlockInfo> = None;
    for (i, block) in blocks.iter().enumerate() {
        let get_block = rpc
            .get_block(i.to_string(), None)
            .await
            .expect("We should have a GetBlock struct");

        let (
            expected_nonce,
            expected_final_sapling_root,
            expected_block_commitments,
            block_info,
            delta,
        ) = get_block_data(&read_state, block.clone(), i, prev_block_info).await;
        prev_block_info = block_info.clone();

        assert_eq!(
            get_block,
            GetBlockResponse::Object(Box::new(BlockObject {
                hash: block.hash(),
                confirmations: (blocks.len() - i).try_into().expect("valid i64"),
                height: Some(Height(i.try_into().expect("valid u32"))),
                time: Some(block.header.time.timestamp()),
                n_tx: block.transactions.len(),
                tx: block
                    .transactions
                    .iter()
                    .map(|tx| GetBlockTransaction::Hash(tx.hash()))
                    .collect(),
                trees,
                size: Some(block.zcash_serialized_size() as i64),
                version: Some(block.header.version),
                merkle_root: Some(block.header.merkle_root),
                block_commitments: Some(expected_block_commitments),
                final_sapling_root: Some(expected_final_sapling_root),
                final_orchard_root: None,
                nonce: Some(expected_nonce),
                bits: Some(block.header.difficulty_threshold),
                difficulty: Some(
                    block
                        .header
                        .difficulty_threshold
                        .relative_to_network(&Mainnet)
                ),
                previous_block_hash: Some(block.header.previous_block_hash),
                next_block_hash: blocks.get(i + 1).map(|b| b.hash()),
                solution: Some(block.header.solution),
                chain_supply: block_info
                    .as_ref()
                    .map(|d| GetBlockchainInfoBalance::chain_supply(*d.value_pools())),
                nsm_value_balance: block_info.as_ref().map(|d| GetBlockchainInfoBalance::nsm(
                    &Mainnet,
                    Height(i.try_into().expect("valid u32")),
                    d.value_pools().nsm_amount(),
                    delta.map(|delta| delta.nsm_amount())
                )),
                value_pools: block_info
                    .map(|d| GetBlockchainInfoBalance::value_pools(*d.value_pools(), delta)),
            }))
        );
    }

    // Make hash calls with no verbosity (defaults to 1) and check response
    let mut prev_block_info: Option<BlockInfo> = None;
    for (i, block) in blocks.iter().enumerate() {
        let get_block = rpc
            .get_block(blocks[i].hash().to_string(), None)
            .await
            .expect("We should have a GetBlock struct");

        let (
            expected_nonce,
            expected_final_sapling_root,
            expected_block_commitments,
            block_info,
            delta,
        ) = get_block_data(&read_state, block.clone(), i, prev_block_info).await;
        prev_block_info = block_info.clone();

        assert_eq!(
            get_block,
            GetBlockResponse::Object(Box::new(BlockObject {
                hash: block.hash(),
                confirmations: (blocks.len() - i).try_into().expect("valid i64"),
                height: Some(Height(i.try_into().expect("valid u32"))),
                time: Some(block.header.time.timestamp()),
                n_tx: block.transactions.len(),
                tx: block
                    .transactions
                    .iter()
                    .map(|tx| GetBlockTransaction::Hash(tx.hash()))
                    .collect(),
                trees,
                size: Some(block.zcash_serialized_size() as i64),
                version: Some(block.header.version),
                merkle_root: Some(block.header.merkle_root),
                block_commitments: Some(expected_block_commitments),
                final_sapling_root: Some(expected_final_sapling_root),
                final_orchard_root: None,
                nonce: Some(expected_nonce),
                bits: Some(block.header.difficulty_threshold),
                difficulty: Some(
                    block
                        .header
                        .difficulty_threshold
                        .relative_to_network(&Mainnet)
                ),
                previous_block_hash: Some(block.header.previous_block_hash),
                next_block_hash: blocks.get(i + 1).map(|b| b.hash()),
                solution: Some(block.header.solution),
                chain_supply: block_info
                    .as_ref()
                    .map(|d| GetBlockchainInfoBalance::chain_supply(*d.value_pools())),
                nsm_value_balance: block_info.as_ref().map(|d| GetBlockchainInfoBalance::nsm(
                    &Mainnet,
                    Height(i.try_into().expect("valid u32")),
                    d.value_pools().nsm_amount(),
                    delta.map(|delta| delta.nsm_amount())
                )),
                value_pools: block_info
                    .map(|d| GetBlockchainInfoBalance::value_pools(*d.value_pools(), delta)),
            }))
        );
    }

    mempool.expect_no_requests().await;

    // The queue task should continue without errors or panics
    let rpc_tx_queue_task_result = rpc_tx_queue.now_or_never();
    assert!(rpc_tx_queue_task_result.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getblock_parse_error() {
    let _init_guard = zebra_test::init();

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // Make sure we get an error if Zebra can't parse the block height.
    assert!(rpc
        .get_block("not parsable as height".to_string(), Some(0u8))
        .await
        .is_err());

    assert!(rpc
        .get_block("not parsable as height".to_string(), Some(1u8))
        .await
        .is_err());

    assert!(rpc
        .get_block("not parsable as height".to_string(), None)
        .await
        .is_err());

    mempool.expect_no_requests().await;
    read_state.expect_no_requests().await;

    // The queue task should continue without errors or panics
    let rpc_tx_queue_task_result = rpc_tx_queue.now_or_never();
    assert!(rpc_tx_queue_task_result.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getblock_missing_error() {
    let _init_guard = zebra_test::init();

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // Make sure Zebra returns the correct error code `-8` for missing blocks
    // https://github.com/zcash/lightwalletd/blob/v0.4.16/common/common.go#L287-L290
    let block_future = tokio::spawn(async move { rpc.get_block("0".to_string(), Some(0u8)).await });

    // Make the mock service respond with no block
    let response_handler = read_state
        .expect_request(zebra_state::ReadRequest::RawBlock(Height(0).into()))
        .await;
    response_handler.respond(zebra_state::ReadResponse::RawBlock(None));

    let block_response = block_future.await.expect("block future should not panic");
    let block_response =
        block_response.expect_err("unexpected success from missing block state response");
    assert_eq!(block_response.code(), ErrorCode::ServerError(-8).code());

    // Now check the error string the way `lightwalletd` checks it
    assert_eq!(
        serde_json::to_string(&block_response)
            .expect("unexpected error serializing JSON error")
            .split(':')
            .nth(1)
            .expect("unexpectedly low number of error fields")
            .split(',')
            .next(),
        Some("-8")
    );

    mempool.expect_no_requests().await;
    read_state.expect_no_requests().await;

    // The queue task should continue without errors or panics
    let rpc_tx_queue_task_result = rpc_tx_queue.now_or_never();
    assert!(rpc_tx_queue_task_result.is_none());
}

/// Regression test for GHSA-x6v8-c2xp-928m — panics (aborts) before the fix.
///
/// When `Depth` returns `None` (side-chain block), `get_block_header` sets
/// `confirmations = -1`:
/// https://github.com/ZcashFoundation/zebra/blob/v5.2.0/zebra-rpc/src/methods.rs#L1508
/// The old code narrowed that to `u32` via `.try_into().expect()`, which panicked.
///
/// The fix changes `TransactionObject.confirmations` from `u32` to `i64`, matching
/// zcashd's signed `int`:
/// https://github.com/zcash/zcash/blob/v6.3.0/src/rpc/rawtransaction.cpp#L311
/// https://github.com/zcash/zcash/blob/v6.3.0/src/rpc/blockchain.cpp#L404
#[tokio::test(flavor = "multi_thread")]
async fn rpc_getblock_side_chain_verbosity2_does_not_panic() {
    let _init_guard = zebra_test::init();

    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES
        .zcash_deserialize_into()
        .unwrap();
    let block_hash = block.hash();
    let block_header = block.header.clone();
    let block_size = block.zcash_serialized_size();
    let previous_block_hash = block.header.previous_block_hash;

    let mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut read_state: MockService<_, _, _, BoxError> = MockService::build()
        .with_max_request_delay(std::time::Duration::from_secs(5))
        .for_unit_tests();

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    let rpc_clone = rpc.clone();
    let hash_str = block_hash.to_string();
    let block_future = tokio::spawn(async move { rpc_clone.get_block(hash_str, Some(2u8)).await });

    // get_block_header: BlockHeader, SaplingTree, Depth (None = side chain)
    read_state
        .expect_request(ReadRequest::BlockHeader(block_hash.into()))
        .await
        .respond(ReadResponse::BlockHeader {
            header: block_header,
            hash: block_hash,
            height: zebra_chain::block::Height(0),
            next_block_hash: None,
        });
    read_state
        .expect_request(ReadRequest::SaplingTree(block_hash.into()))
        .await
        .respond(ReadResponse::SaplingTree(Some(Default::default())));
    read_state
        .expect_request(ReadRequest::Depth(block_hash))
        .await
        .respond(ReadResponse::Depth(None));

    // get_block: BlockAndSize, OrchardTree, IronwoodTree, BlockInfo x2
    read_state
        .expect_request(ReadRequest::BlockAndSize(block_hash.into()))
        .await
        .respond(ReadResponse::BlockAndSize(Some((block, block_size))));
    read_state
        .expect_request(ReadRequest::OrchardTree(block_hash.into()))
        .await
        .respond(ReadResponse::OrchardTree(Some(Default::default())));
    read_state
        .expect_request(ReadRequest::IronwoodTree(block_hash.into()))
        .await
        .respond(ReadResponse::IronwoodTree(Some(Default::default())));
    read_state
        .expect_request(ReadRequest::BlockInfo(previous_block_hash.into()))
        .await
        .respond(ReadResponse::BlockInfo(None));
    read_state
        .expect_request(ReadRequest::BlockInfo(block_hash.into()))
        .await
        .respond(ReadResponse::BlockInfo(Some(BlockInfo::default())));

    let block_response = block_future
        .await
        .expect("task should not panic")
        .expect("getblock should succeed for side-chain blocks");

    let GetBlockResponse::Object(obj) = block_response else {
        panic!("expected verbosity-2 getblock to return an object");
    };

    assert_eq!(
        obj.confirmations, -1,
        "side-chain confirmations should be -1"
    );

    // Each transaction object must be labeled as side-chain (height=-1,
    // confirmations=0) rather than panicking on the u32 cast.
    for actual_tx in &obj.tx {
        let GetBlockTransaction::Object(tx_obj) = actual_tx else {
            panic!("verbosity-2 returns transaction objects");
        };
        assert_eq!(tx_obj.height, Some(-1));
        assert_eq!(tx_obj.confirmations, Some(0));
    }
}

/// Returns a balance of `zat` zatoshis.
fn balance_zat(zat: i64) -> Amount<NonNegative> {
    Amount::try_from(zat).expect("test balances are valid")
}

/// Returns a change of `zat` zatoshis.
fn change_zat(zat: i64) -> Amount<NegativeAllowed> {
    Amount::try_from(zat).expect("test changes are valid")
}

/// Returns block balances with the given transparent, Orchard, and NSM amounts, in zatoshis.
fn block_info_with_balances(transparent_zat: i64, orchard_zat: i64, nsm_zat: i64) -> BlockInfo {
    let mut value_pools = ValueBalance::from_transparent_amount(balance_zat(transparent_zat));
    value_pools
        .set_orchard_value_balance(ValueBalance::from_orchard_amount(balance_zat(orchard_zat)));
    value_pools.set_nsm_amount(balance_zat(nsm_zat));
    BlockInfo::new(value_pools, 0)
}

/// Returns the entry with `id` in a `getblock` response's `valuePools`.
fn value_pool<'a>(obj: &'a BlockObject, id: &str) -> &'a GetBlockchainInfoBalance {
    obj.value_pools
        .as_ref()
        .expect("the response has value pools")
        .iter()
        .find(|pool| pool.id() == id)
        .expect("the response has every value pool")
}

/// Calls verbose `getblock` for `block` on Mainnet, with a mock state that reports the block at
/// `height` in the best chain, and the parent and block balances as `prev_block_info` and
/// `block_info`.
pub(super) async fn getblock_with_block_info(
    block: Arc<Block>,
    verbosity: u8,
    height: Height,
    prev_block_info: Option<BlockInfo>,
    block_info: BlockInfo,
) -> BlockObject {
    let block_hash = block.hash();
    let block_size = block.zcash_serialized_size();
    let previous_block_hash = block.header.previous_block_hash;

    let mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut read_state: MockService<_, _, _, BoxError> = MockService::build()
        .with_max_request_delay(std::time::Duration::from_secs(5))
        .for_unit_tests();

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    let hash_str = block_hash.to_string();
    let block_future = tokio::spawn(async move { rpc.get_block(hash_str, Some(verbosity)).await });

    read_state
        .expect_request(ReadRequest::BlockHeader(block_hash.into()))
        .await
        .respond(ReadResponse::BlockHeader {
            header: block.header.clone(),
            hash: block_hash,
            height,
            next_block_hash: None,
        });
    read_state
        .expect_request(ReadRequest::SaplingTree(block_hash.into()))
        .await
        .respond(ReadResponse::SaplingTree(Some(Default::default())));
    read_state
        .expect_request(ReadRequest::Depth(block_hash))
        .await
        .respond(ReadResponse::Depth(Some(0)));

    if verbosity == 3 {
        read_state
            .expect_request(ReadRequest::SpentOutputs(block_hash.into()))
            .await
            .respond(ReadResponse::SpentOutputs(None));
    }

    if verbosity == 1 {
        let tx_ids: Arc<[transaction::Hash]> =
            block.transactions.iter().map(|tx| tx.hash()).collect();
        read_state
            .expect_request(ReadRequest::TransactionIdsForBlock(block_hash.into()))
            .await
            .respond(ReadResponse::TransactionIdsForBlock(Some(tx_ids)));
    } else {
        read_state
            .expect_request(ReadRequest::BlockAndSize(block_hash.into()))
            .await
            .respond(ReadResponse::BlockAndSize(Some((block, block_size))));
    }
    read_state
        .expect_request(ReadRequest::OrchardTree(block_hash.into()))
        .await
        .respond(ReadResponse::OrchardTree(Some(Default::default())));
    read_state
        .expect_request(ReadRequest::IronwoodTree(block_hash.into()))
        .await
        .respond(ReadResponse::IronwoodTree(Some(Default::default())));
    read_state
        .expect_request(ReadRequest::BlockInfo(previous_block_hash.into()))
        .await
        .respond(ReadResponse::BlockInfo(prev_block_info));
    read_state
        .expect_request(ReadRequest::BlockInfo(block_hash.into()))
        .await
        .respond(ReadResponse::BlockInfo(Some(block_info)));

    let GetBlockResponse::Object(obj) = block_future
        .await
        .expect("task should not panic")
        .expect("getblock should succeed")
    else {
        panic!("verbose getblock returns an object");
    };

    *obj
}

/// If the parent block's balances are missing, for example after a reorg between the state
/// reads, `getblock` reports the block's balances without changes, rather than reporting each
/// whole balance as the block's change.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_getblock_omits_value_changes_without_parent_balances() {
    let _init_guard = zebra_test::init();

    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into()
        .unwrap();

    for verbosity in 1..=3 {
        let obj = getblock_with_block_info(
            block.clone(),
            verbosity,
            Height(1),
            None,
            block_info_with_balances(500_000_000, 300_000_000, 200_000_000),
        )
        .await;

        let pools = obj
            .value_pools
            .as_ref()
            .expect("the response has value pools");
        assert!(pools.iter().all(|pool| pool.value_delta_zat().is_none()));
        assert!(pools.iter().all(|pool| pool.value_delta().is_none()));
        assert_eq!(
            value_pool(&obj, "transparent").chain_value_zat(),
            balance_zat(500_000_000)
        );

        let nsm = obj
            .nsm_value_balance
            .as_ref()
            .expect("the response has the NSM balance");
        assert_eq!(nsm.chain_value_zat(), balance_zat(200_000_000));
        assert_eq!(nsm.value_delta_zat(), None);
    }
}

/// The balances before the genesis block are zero, so the genesis block's changes are its
/// balances.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_getblock_genesis_value_changes_are_its_balances() {
    let _init_guard = zebra_test::init();

    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES
        .zcash_deserialize_into()
        .unwrap();

    for verbosity in 1..=3 {
        let obj = getblock_with_block_info(
            block.clone(),
            verbosity,
            Height(0),
            None,
            block_info_with_balances(500_000_000, 0, 0),
        )
        .await;

        assert_eq!(
            value_pool(&obj, "transparent").value_delta_zat(),
            Some(change_zat(500_000_000))
        );
        assert_eq!(
            value_pool(&obj, "orchard").value_delta_zat(),
            Some(Amount::zero())
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getblockheader() {
    let _init_guard = zebra_test::init();

    // Create a continuous chain of mainnet blocks from genesis
    let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
        .values()
        .map(|block_bytes| block_bytes.zcash_deserialize_into().unwrap())
        .collect();

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let (state, read_state, tip, _) = zebra_state::populated_state(blocks.clone(), &Mainnet).await;

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // Make height calls with verbose=false and check response
    for (i, block) in blocks.iter().enumerate() {
        let expected_result = GetBlockHeaderResponse::Raw(HexData(
            block
                .header
                .clone()
                .zcash_serialize_to_vec()
                .expect("test block header should serialize"),
        ));

        let hash = block.hash();
        let height = Height(i as u32);

        for hash_or_height in [HashOrHeight::from(height), hash.into()] {
            let get_block_header = rpc
                .get_block_header(hash_or_height.to_string(), Some(false))
                .await
                .expect("we should have a GetBlockHeader struct");
            assert_eq!(get_block_header, expected_result);
        }

        let zebra_state::ReadResponse::SaplingTree(sapling_tree) = read_state
            .clone()
            .oneshot(zebra_state::ReadRequest::SaplingTree(height.into()))
            .await
            .expect("should have sapling tree for block hash")
        else {
            panic!("unexpected response to SaplingTree request")
        };

        let mut expected_nonce = *block.header.nonce;
        expected_nonce.reverse();
        let sapling_tree = sapling_tree.expect("should always have sapling root");
        let expected_final_sapling_root: [u8; 32] = if sapling_tree.position().is_some() {
            let mut root: [u8; 32] = sapling_tree.root().into();
            root.reverse();
            root
        } else {
            [0; 32]
        };

        let expected_result = GetBlockHeaderResponse::Object(Box::new(BlockHeaderObject {
            hash,
            confirmations: 11 - i as i64,
            height,
            version: 4,
            merkle_root: block.header.merkle_root,
            block_commitments: block.header.commitment_bytes.0,
            final_sapling_root: expected_final_sapling_root,
            sapling_tree_size: sapling_tree.count(),
            time: block.header.time.timestamp(),
            nonce: expected_nonce,
            solution: block.header.solution,
            bits: block.header.difficulty_threshold,
            difficulty: block
                .header
                .difficulty_threshold
                .relative_to_network(&Mainnet),
            previous_block_hash: block.header.previous_block_hash,
            next_block_hash: blocks.get(i + 1).map(|b| b.hash()),
        }));

        for hash_or_height in [HashOrHeight::from(Height(i as u32)), block.hash().into()] {
            let get_block_header = rpc
                .get_block_header(hash_or_height.to_string(), Some(true))
                .await
                .expect("we should have a GetBlockHeader struct");
            assert_eq!(get_block_header, expected_result);
        }
    }

    // Test negative heights: -1 should return a header for block 10, -2 block header 9, etc.
    for neg_height in (-10..=-1).rev() {
        // Convert negative height to corresponding index
        let index = (neg_height + (blocks.len() as i32)) as usize;

        let expected_result =
            GetBlockHeaderResponse::Raw(HexData(blocks[index].header.clone().as_bytes()));

        let get_block = rpc
            .get_block_header(neg_height.to_string(), Some(false))
            .await
            .expect("We should have a GetBlock struct");

        assert_eq!(get_block, expected_result);
    }

    mempool.expect_no_requests().await;

    // The queue task should continue without errors or panics
    let rpc_tx_queue_task_result = rpc_tx_queue.now_or_never();
    assert!(rpc_tx_queue_task_result.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getbestblockhash() {
    let _init_guard = zebra_test::init();

    // Create a continuous chain of mainnet blocks from genesis
    let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
        .values()
        .map(|block_bytes| block_bytes.zcash_deserialize_into().unwrap())
        .collect();

    // Get the hash of the block at the tip using hardcoded block tip bytes.
    // We want to test the RPC response is equal to this hash
    let tip_block = blocks.last().unwrap();
    let tip_block_hash = tip_block.hash();

    // Get a mempool handle
    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    // Create a populated state service, the tip will be in `NUMBER_OF_BLOCKS`.
    let (state, read_state, tip, _) = zebra_state::populated_state(blocks.clone(), &Mainnet).await;

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // Get the tip hash using RPC method `get_best_block_hash`
    let get_best_block_hash = rpc
        .get_best_block_hash()
        .expect("We should have a GetBlockHash struct");
    let response_hash = get_best_block_hash.0;

    // Check if response is equal to block 10 hash.
    assert_eq!(response_hash, tip_block_hash);

    mempool.expect_no_requests().await;

    // The queue task should continue without errors or panics
    let rpc_tx_queue_task_result = rpc_tx_queue.now_or_never();
    assert!(rpc_tx_queue_task_result.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getrawtransaction() {
    let _init_guard = zebra_test::init();

    // Create a continuous chain of mainnet blocks from genesis
    let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
        .values()
        .map(|block_bytes| block_bytes.zcash_deserialize_into().unwrap())
        .collect();

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let (state, read_state, _, _) = zebra_state::populated_state(blocks.clone(), &Mainnet).await;

    let (tip, tip_sender) = MockChainTip::new();
    tip_sender.send_best_tip_height(Height(10));

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // Test case where transaction is in mempool.
    // Skip genesis because its tx is not indexed.
    for block in blocks.iter().skip(1) {
        for tx in block.transactions.iter() {
            let mempool_req = mempool
                .expect_request_that(|request| {
                    if let mempool::Request::TransactionsByMinedId(ids) = request {
                        ids.len() == 1 && ids.contains(&tx.hash())
                    } else {
                        false
                    }
                })
                .map(|responder| {
                    responder.respond(mempool::Response::Transactions(vec![UnminedTx {
                        id: UnminedTxId::Legacy(tx.hash()),
                        transaction: tx.clone(),
                        size: 0,
                        conventional_fee: Amount::zero(),
                    }]));
                });

            let rpc_req = rpc.get_raw_transaction(tx.hash().encode_hex(), Some(0u8), None);

            let (rsp, _) = futures::join!(rpc_req, mempool_req);
            let get_tx = rsp.expect("we should have a `GetRawTransaction` struct");

            if let GetRawTransactionResponse::Raw(raw_tx) = get_tx {
                assert_eq!(raw_tx.as_ref(), tx.zcash_serialize_to_vec().unwrap());
            } else {
                unreachable!("Should return a Raw enum")
            }
        }
    }

    let make_mempool_req = |tx_hash: transaction::Hash| {
        let mut mempool = mempool.clone();

        async move {
            mempool
                .expect_request_that(|request| {
                    if let mempool::Request::TransactionsByMinedId(ids) = request {
                        ids.len() == 1 && ids.contains(&tx_hash)
                    } else {
                        false
                    }
                })
                .await
                .respond(mempool::Response::Transactions(vec![]));
        }
    };

    let run_state_test_case = |block_idx: usize, block: Arc<Block>, tx: Arc<Transaction>| {
        let read_state = read_state.clone();
        let txid = tx.hash();
        let hex_txid = txid.encode_hex::<String>();

        let get_tx_verbose_0_req = rpc.get_raw_transaction(hex_txid.clone(), Some(0u8), None);
        let get_tx_verbose_1_req = rpc.get_raw_transaction(hex_txid, Some(1u8), None);

        async move {
            let (response, _) = futures::join!(get_tx_verbose_0_req, make_mempool_req(txid));
            let get_tx = response.expect("We should have a GetRawTransaction struct");
            if let GetRawTransactionResponse::Raw(raw_tx) = get_tx {
                assert_eq!(raw_tx.as_ref(), tx.zcash_serialize_to_vec().unwrap());
            } else {
                unreachable!("Should return a Raw enum")
            }

            let (response, _) = futures::join!(get_tx_verbose_1_req, make_mempool_req(txid));

            let transaction_object =
                match response.expect("We should have a GetRawTransaction struct") {
                    GetRawTransactionResponse::Object(transaction_object) => transaction_object,
                    GetRawTransactionResponse::Raw(_) => {
                        panic!("Expected GetRawTransaction::Object, got Raw")
                    }
                };
            let TransactionObject {
                hex,
                height,
                confirmations,
                ..
            } = *transaction_object;

            let height = height.expect("state requests should have height");
            let confirmations = confirmations.expect("state requests should have confirmations");

            assert_eq!(hex.as_ref(), tx.zcash_serialize_to_vec().unwrap());
            assert_eq!(height, block_idx as i32);

            let depth_response = read_state
                .oneshot(zebra_state::ReadRequest::Depth(block.hash()))
                .await
                .expect("state request should succeed");

            let zebra_state::ReadResponse::Depth(depth) = depth_response else {
                panic!("unexpected response to Depth request");
            };

            let expected_confirmations: i64 = (1 + depth.expect("depth should be Some")).into();

            (confirmations, expected_confirmations)
        }
    };

    // Test case where transaction is _not_ in mempool.
    // Skip genesis because its tx is not indexed.
    for (block_idx, block) in blocks.iter().enumerate().skip(1) {
        for tx in block.transactions.iter() {
            let (confirmations, expected_confirmations) =
                run_state_test_case(block_idx, block.clone(), tx.clone()).await;
            assert_eq!(confirmations, expected_confirmations);
        }
    }

    // Test case where transaction is _not_ in mempool with a fake chain tip height of 0
    // Skip genesis because its tx is not indexed.
    tip_sender.send_best_tip_height(Height(0));
    for (block_idx, block) in blocks.iter().enumerate().skip(1) {
        for tx in block.transactions.iter() {
            let (confirmations, expected_confirmations) =
                run_state_test_case(block_idx, block.clone(), tx.clone()).await;

            let is_confirmations_within_bounds = confirmations <= expected_confirmations;

            assert!(
                is_confirmations_within_bounds,
                "confirmations should be at or below depth + 1"
            );
        }
    }

    // Test case where transaction is _not_ in mempool with a fake chain tip height of 0
    // Skip genesis because its tx is not indexed.
    tip_sender.send_best_tip_height(Height(20));
    for (block_idx, block) in blocks.iter().enumerate().skip(1) {
        for tx in block.transactions.iter() {
            let (confirmations, expected_confirmations) =
                run_state_test_case(block_idx, block.clone(), tx.clone()).await;

            let is_confirmations_within_bounds = confirmations <= expected_confirmations;

            assert!(
                is_confirmations_within_bounds,
                "confirmations should be at or below depth + 1"
            );
        }
    }

    // The queue task should continue without errors or panics
    let rpc_tx_queue_task_result = rpc_tx_queue.now_or_never();
    assert!(rpc_tx_queue_task_result.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getaddresstxids_invalid_arguments() {
    let _init_guard = zebra_test::init();

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    // Create a continuous chain of mainnet blocks from genesis
    let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
        .values()
        .map(|block_bytes| block_bytes.zcash_deserialize_into().unwrap())
        .collect();

    // Create a populated state service
    let (state, read_state, tip, _) = zebra_state::populated_state(blocks.clone(), &Mainnet).await;

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // call the method with an invalid address string
    let rpc_rsp = rpc
        .get_address_tx_ids(GetAddressTxIdsRequest {
            addresses: vec!["t1invalidaddress".to_owned()],
            start: Some(1),
            end: Some(2),
        })
        .await
        .unwrap_err();

    assert_eq!(rpc_rsp.code(), ErrorCode::ServerError(-5).code());

    mempool.expect_no_requests().await;

    // create a valid address
    let address = "t3Vz22vK5z2LcKEdg16Yv4FFneEL1zg9ojd".to_string();
    let addresses = vec![address.clone()];

    // call the method with start greater than end
    let start: Option<u32> = Some(2);
    let end: Option<u32> = Some(1);
    let error = rpc
        .get_address_tx_ids(GetAddressTxIdsRequest {
            addresses: addresses.clone(),
            start,
            end,
        })
        .await
        .unwrap_err();
    assert_eq!(
        error.message(),
        "start Height(2) must be less than or equal to end Height(1)".to_string()
    );

    mempool.expect_no_requests().await;

    // The queue task should continue without errors or panics
    let rpc_tx_queue_task_result = rpc_tx_queue.now_or_never();
    assert!(rpc_tx_queue_task_result.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getaddresstxids_response() {
    let _init_guard = zebra_test::init();

    for network in test_networks::public() {
        let blocks: Vec<Arc<Block>> = network
            .blockchain_map()
            .values()
            .map(|block_bytes| block_bytes.zcash_deserialize_into().unwrap())
            .collect();
        // The first few blocks after genesis send funds to the same founders reward address,
        // in one output per coinbase transaction.
        //
        // Get the coinbase transaction of the first block
        // (the genesis block coinbase transaction is ignored by the consensus rules).
        let first_block_first_transaction = &blocks[1].transactions[0];

        // Get the address.
        let address = first_block_first_transaction.outputs()[1]
            .address(&network)
            .unwrap();

        // Create a populated state service
        let (_, read_state, latest_chain_tip, _chain_tip_change) =
            zebra_state::populated_state(blocks.to_owned(), &network).await;

        if network == Mainnet {
            // Keep every range and its full no-request window, but overlap independent cases.
            let ranges = (1..=10).flat_map(|start| (start..=10).map(move |end| (start, end)));
            futures::future::join_all(ranges.map(|(start, end)| {
                rpc_getaddresstxids_response_with(
                    &network,
                    Some(start),
                    Some(end),
                    &address,
                    &read_state,
                    &latest_chain_tip,
                    usize::try_from(end - start + 1).expect("range contains at most ten blocks"),
                )
            }))
            .await;
        } else {
            // Just test the full range for testnet.
            rpc_getaddresstxids_response_with(
                &network,
                Some(1),
                Some(10),
                &address,
                &read_state,
                &latest_chain_tip,
                // response should be limited to the chain size.
                10,
            )
            .await;
        }

        // No range arguments should be equivalent to the full range.
        rpc_getaddresstxids_response_with(
            &network,
            None,
            None,
            &address,
            &read_state,
            &latest_chain_tip,
            10,
        )
        .await;

        // Range of 0s should be equivalent to the full range.
        rpc_getaddresstxids_response_with(
            &network,
            Some(0),
            Some(0),
            &address,
            &read_state,
            &latest_chain_tip,
            10,
        )
        .await;

        // Start and outside of the range should use the chain tip.
        rpc_getaddresstxids_response_with(
            &network,
            Some(11),
            Some(11),
            &address,
            &read_state,
            &latest_chain_tip,
            1,
        )
        .await;

        // End outside the range should use the chain tip.
        rpc_getaddresstxids_response_with(
            &network,
            None,
            Some(11),
            &address,
            &read_state,
            &latest_chain_tip,
            10,
        )
        .await;

        // Start outside the range should use the chain tip.
        rpc_getaddresstxids_response_with(
            &network,
            Some(11),
            None,
            &address,
            &read_state,
            &latest_chain_tip,
            1,
        )
        .await;
    }
}

async fn rpc_getaddresstxids_response_with(
    network: &Network,
    start: Option<u32>,
    end: Option<u32>,
    address: &transparent::Address,
    read_state: &ReadStateService,
    tip: &LatestChainTip,
    expected_response_len: usize,
) {
    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, rpc_tx_queue) = RpcImpl::new(
        network.clone(),
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        state,
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        tip.clone(),
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // call the method with valid arguments
    let addresses = vec![address.to_string()];
    let response = rpc
        .get_address_tx_ids(GetAddressTxIdsRequest {
            addresses,
            start,
            end,
        })
        .await
        .expect("arguments are valid so no error can happen here");

    // One founders reward output per coinbase transactions, no other transactions.
    assert_eq!(response.len(), expected_response_len);

    mempool.expect_no_requests().await;

    // Shut down the queue task, to close the state's file descriptors.
    // (If we don't, opening ~100 simultaneous states causes process file descriptor limit errors.)
    //
    // TODO: abort all the join handles in all the tests, except one?
    rpc_tx_queue.abort();

    // The queue task should not have panicked or exited by itself.
    // It can still be running, or it can have exited due to the abort.
    let rpc_tx_queue_task_result = rpc_tx_queue.now_or_never();
    assert!(
        rpc_tx_queue_task_result.is_none()
            || rpc_tx_queue_task_result
                .unwrap()
                .unwrap_err()
                .is_cancelled()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn getaddresstxids_single_equals_object_full_range() {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;

    let blocks: Vec<Arc<Block>> = network
        .blockchain_map()
        .values()
        .map(|block_bytes| block_bytes.zcash_deserialize_into().unwrap())
        .collect();

    let first_block_first_tx = &blocks[1].transactions[0];
    let address = first_block_first_tx.outputs()[1]
        .address(&network)
        .expect("should get address from coinbase output");

    let (_, read_state, tip, _) = zebra_state::populated_state(blocks.clone(), &network).await;

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    let (_tx, rx) = tokio::sync::watch::channel(None);

    let (rpc, queue) = RpcImpl::new(
        network,
        Default::default(),
        false,
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        state,
        Buffer::new(read_state, 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    let addr_str = address.to_string();

    let object_response = rpc
        .get_address_tx_ids(GetAddressTxIdsRequest {
            addresses: vec![addr_str.clone()],
            start: None,
            end: None,
        })
        .await
        .expect("Object variant should succeed");

    let request = DGetAddressTxIdsRequest::Single(addr_str.clone());

    let single_response = rpc
        .get_address_tx_ids(request.into())
        .await
        .expect("Single variant should succeed");

    assert_eq!(
        single_response, object_response,
        "Single(String) must return the same result as Object with full range"
    );

    mempool.expect_no_requests().await;
    queue.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getaddressutxos_invalid_arguments() {
    let _init_guard = zebra_test::init();

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state, 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // call the method with an invalid address string
    let error = rpc
        .get_address_utxos(GetAddressUtxosRequest::new(
            vec!["t1invalidaddress".to_owned()],
            false,
        ))
        .await
        .unwrap_err();

    assert_eq!(error.code(), ErrorCode::ServerError(-5).code());

    mempool.expect_no_requests().await;
    read_state.expect_no_requests().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getaddressutxos_response() {
    let _init_guard = zebra_test::init();

    let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
        .values()
        .map(|block_bytes| block_bytes.zcash_deserialize_into().unwrap())
        .collect();

    // Get the hash of the block at the tip using hardcoded block tip bytes.
    // We want to test the RPC response is equal to this hash
    let tip_block = blocks.last().unwrap();
    let tip_block_hash = tip_block.hash();
    let tip_block_height = tip_block.coinbase_height().unwrap();

    // get the first transaction of the first block
    let first_block_first_transaction = &blocks[1].transactions[0];
    // get the address, this is always `t3Vz22vK5z2LcKEdg16Yv4FFneEL1zg9ojd`
    let address = &first_block_first_transaction.outputs()[1]
        .address(&Mainnet)
        .unwrap();

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    // Create a populated state service
    let (state, read_state, tip, _) = zebra_state::populated_state(blocks.clone(), &Mainnet).await;

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        state.clone(),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // call the method with a valid address
    let addresses = vec![address.to_string()];
    let response = rpc
        .get_address_utxos(GetAddressUtxosRequest::new(addresses, false))
        .await
        .expect("address is valid so no error can happen here");

    // there are 10 outputs for provided address
    let GetAddressUtxosResponse::Utxos(response) = response else {
        panic!("expected GetAddressUtxosResponse::ChainInfoFalse variant");
    };
    assert_eq!(response.len(), 10);

    mempool.expect_no_requests().await;

    // call the method with a valid address, single argument
    let response = rpc
        .get_address_utxos(DGetAddressUtxosRequest::Single(address.to_string()).into())
        .await
        .expect("address is valid so no error can happen here");

    // there are 10 outputs for provided address
    let GetAddressUtxosResponse::Utxos(response) = response else {
        panic!("expected GetAddressUtxosResponse::ChainInfoFalse variant");
    };
    assert_eq!(response.len(), 10);

    mempool.expect_no_requests().await;

    // call the method with a valid address, and chainInfo = true
    let addresses = vec![address.to_string()];
    let response = rpc
        .get_address_utxos(GetAddressUtxosRequest::new(addresses, true))
        .await
        .expect("address is valid so no error can happen here");

    // there are 10 outputs for provided address
    let GetAddressUtxosResponse::UtxosAndChainInfo(response) = response else {
        panic!("expected GetAddressUtxosResponse::ChainInfoTrue variant");
    };
    assert_eq!(response.utxos().len(), 10);
    assert_eq!(response.hash(), tip_block_hash);
    assert_eq!(response.height(), tip_block_height);

    mempool.expect_no_requests().await;
}

/// Checks that `startHeight` and `maxEntries` select the same UTXOs that filtering the full
/// response would have, now that the state applies them to the index scan instead.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_getaddressutxos_limits() {
    let _init_guard = zebra_test::init();

    let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
        .values()
        .map(|block_bytes| block_bytes.zcash_deserialize_into().unwrap())
        .collect();

    // The address that receives the second output of every coinbase transaction,
    // which is always `t3Vz22vK5z2LcKEdg16Yv4FFneEL1zg9ojd`.
    let address = &blocks[1].transactions[0].outputs()[1]
        .address(&Mainnet)
        .unwrap();

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let (state, read_state, tip, _) = zebra_state::populated_state(blocks.clone(), &Mainnet).await;

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        state.clone(),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    let addresses = vec![address.to_string()];

    macro_rules! utxos {
        ($start_height:expr, $max_entries:expr) => {{
            let response = rpc
                .get_address_utxos(
                    GetAddressUtxosRequest::new(addresses.clone(), false)
                        .with_limits($start_height, $max_entries),
                )
                .await
                .expect("address is valid so no error can happen here");

            let GetAddressUtxosResponse::Utxos(utxos) = response else {
                panic!("expected GetAddressUtxosResponse::ChainInfoFalse variant");
            };

            utxos
        }};
    }

    // Unset limits return everything, exactly as they did before the limits existed.
    let all = utxos!(0, 0);
    assert_eq!(all.len(), 10);

    // A limit takes the first entries in chain order, not an arbitrary subset.
    assert_eq!(utxos!(0, 3), all[..3].to_vec());

    // A start height drops the entries below it, and keeps the rest in the same order.
    let start_height = all[5].height().0;
    let from_start_height: Vec<_> = all
        .iter()
        .filter(|utxo| utxo.height().0 >= start_height)
        .cloned()
        .collect();
    assert_eq!(utxos!(u64::from(start_height), 0), from_start_height);

    // Together, they take the first entries at or above the start height. A backend that
    // truncated before filtering by height would return the entries below it instead.
    assert_eq!(
        utxos!(u64::from(start_height), 2),
        from_start_height[..2].to_vec()
    );

    // A start height past the tip selects nothing, and one past the maximum block height is
    // clamped rather than rejected.
    assert!(utxos!(u64::from(u32::MAX), 0).is_empty());
    assert!(utxos!(u64::from(u32::MAX) + 1, 0).is_empty());

    mempool.expect_no_requests().await;
}

/// Checks that the address RPCs reject queries over the result cap, and requests
/// with too many addresses, instead of doing unbounded work.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_address_queries_are_capped() {
    let _init_guard = zebra_test::init();

    let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
        .values()
        .map(|block_bytes| block_bytes.zcash_deserialize_into().unwrap())
        .collect();
    let (state, read_state, tip, _) = zebra_state::populated_state(blocks, &Mainnet).await;

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        MockService::build().for_unit_tests::<_, _, BoxError>(),
        state,
        Buffer::new(read_state, 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );
    let rpc = rpc.with_max_address_query_results(3);

    // This address receives an output in every block, so it has 10 transactions and UTXOs.
    let addresses = vec!["t3Vz22vK5z2LcKEdg16Yv4FFneEL1zg9ojd".to_string()];
    let invalid_params = i32::from(server::error::LegacyCode::InvalidParameter);
    let tx_ids = |end| {
        rpc.get_address_tx_ids(GetAddressTxIdsRequest {
            addresses: addresses.clone(),
            start: Some(1),
            end: Some(end),
        })
    };
    let utxos = |max_entries| {
        rpc.get_address_utxos(
            GetAddressUtxosRequest::new(addresses.clone(), false).with_limits(0, max_entries),
        )
    };

    assert_eq!(tx_ids(3).await.expect("at the cap").len(), 3);
    assert_eq!(tx_ids(4).await.unwrap_err().code(), invalid_params);

    assert!(utxos(3).await.is_ok());
    assert_eq!(utxos(0).await.unwrap_err().code(), invalid_params);
    assert_eq!(utxos(4).await.unwrap_err().code(), invalid_params);

    let too_many_addresses = vec![addresses[0].clone(); MAX_REQUEST_ADDRESSES + 1];
    let error = rpc
        .get_address_balance(GetAddressBalanceRequest::new(too_many_addresses))
        .await
        .unwrap_err();
    assert_eq!(error.code(), invalid_params);
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getblockcount() {
    let _init_guard = zebra_test::init();

    // Create a continuous chain of mainnet blocks from genesis
    let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
        .values()
        .map(|block_bytes| block_bytes.zcash_deserialize_into().unwrap())
        .collect();

    // Get the height of the block at the tip using hardcoded block tip bytes.
    // We want to test the RPC response is equal to this hash
    let tip_block = blocks.last().unwrap();
    let tip_block_height = tip_block.coinbase_height().unwrap();

    // Get a mempool handle
    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    // Create a populated state service, the tip will be in `NUMBER_OF_BLOCKS`.
    let (state, read_state, tip, _) = zebra_state::populated_state(blocks.clone(), &Mainnet).await;

    let (block_verifier_router, _, _, _) = zebra_consensus::router::init_test(
        zebra_consensus::Config::default(),
        &Mainnet,
        state.clone(),
    )
    .await;

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        state.clone(),
        Buffer::new(read_state.clone(), 1),
        block_verifier_router,
        MockSyncStatus::default(),
        tip.clone(),
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // Get the tip height using RPC method `get_block_count`
    let get_block_count = rpc.get_block_count().expect("We should have a number");

    // Check if response is equal to block 10 hash.
    assert_eq!(get_block_count, tip_block_height.0);

    mempool.expect_no_requests().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getblockcount_empty_state() {
    let _init_guard = zebra_test::init();

    // Get a mempool handle
    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    // Create an empty state
    let (state, read_state, tip, _) = zebra_state::init_test_services(&Mainnet).await;

    let (block_verifier_router, _, _, _) = zebra_consensus::router::init_test(
        zebra_consensus::Config::default(),
        &Mainnet,
        state.clone(),
    )
    .await;

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        state.clone(),
        Buffer::new(read_state.clone(), 1),
        block_verifier_router,
        MockSyncStatus::default(),
        tip.clone(),
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // Get the tip height using RPC method `get_block_count
    let get_block_count = rpc.get_block_count();

    // state an empty so we should get an error
    assert!(get_block_count.is_err());

    // Check the error we got is the correct one
    assert_eq!(
        get_block_count.err().unwrap().message(),
        "No blocks in state"
    );

    mempool.expect_no_requests().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getpeerinfo() {
    let _init_guard = zebra_test::init();
    let network = Mainnet;

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let (state, read_state, tip, _) = zebra_state::init_test_services(&Mainnet).await;

    let (block_verifier_router, _, _, _) = zebra_consensus::router::init_test(
        zebra_consensus::Config::default(),
        &network,
        state.clone(),
    )
    .await;

    // Add a connected outbound peer
    let outbound_mock_peer_address = zebra_network::types::MetaAddr::new_connected(
        std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1)),
            network.default_port(),
        )
        .into(),
        &PeerServices::NODE_NETWORK,
        false,
        "/Zebra:2.1.0/".to_string(),
        zebra_network::constants::CURRENT_NETWORK_PROTOCOL_VERSION,
    )
    .into_new_meta_addr(
        std::time::Instant::now(),
        zebra_chain::serialization::DateTime32::now(),
    );

    // Add a connected inbound peer
    let inbound_mock_peer_address = zebra_network::types::MetaAddr::new_connected(
        std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1)),
            44444,
        )
        .into(),
        &PeerServices::NODE_NETWORK,
        true,
        "/zcashd:5.8.0/".to_string(),
        zebra_network::constants::CURRENT_NETWORK_PROTOCOL_VERSION,
    )
    .into_new_meta_addr(
        std::time::Instant::now(),
        zebra_chain::serialization::DateTime32::now(),
    );

    // Add a peer that is not connected and will not be displayed in the RPC output
    let not_connected_mock_peer_adderess = zebra_network::types::MetaAddr::new_initial_peer(
        std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1)),
            55555,
        )
        .into(),
    )
    .into_new_meta_addr(
        std::time::Instant::now(),
        zebra_chain::serialization::DateTime32::now(),
    );

    let mock_address_book = MockAddressBookPeers::new(vec![
        outbound_mock_peer_address.clone(),
        inbound_mock_peer_address.clone(),
        not_connected_mock_peer_adderess,
    ]);

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        network,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        state.clone(),
        Buffer::new(read_state.clone(), 1),
        block_verifier_router,
        MockSyncStatus::default(),
        tip.clone(),
        mock_address_book,
        rx,
        None,
    );

    // Call `get_peer_info`
    let get_peer_info = rpc
        .get_peer_info()
        .await
        .expect("We should have an array of addresses");

    // Response of length should be 2. We have 2 connected peers and 1 unconnected peer in the address book.
    assert_eq!(get_peer_info.len(), 2);

    let mut res_iter = get_peer_info.into_iter();
    // Check for the outbound peer
    assert_eq!(
        res_iter
            .next()
            .expect("there should be a mock peer address"),
        PeerInfo::from_meta_addr(outbound_mock_peer_address, 0)
    );

    // Check for the inbound peer
    assert_eq!(
        res_iter
            .next()
            .expect("there should be a mock peer address"),
        PeerInfo::from_meta_addr(inbound_mock_peer_address, 0)
    );

    mempool.expect_no_requests().await;
}

/// Returns a Mainnet RPC whose address book holds `peers`, and whose `getnodeaddresses` reads
/// them if `with_reader` is true. The other services are never called.
fn address_book_rpc(
    peers: Vec<MetaAddr>,
    with_reader: bool,
) -> RpcImpl<
    impl MempoolService,
    impl zebra_state::State,
    impl zebra_state::ReadState,
    NoChainTip,
    MockAddressBookPeers,
    impl BlockVerifierService,
    MockSyncStatus,
> {
    let mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool, 1),
        Buffer::new(state, 1),
        Buffer::new(read_state, 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::new(peers.clone()),
        rx,
        None,
    );

    if with_reader {
        let listener = "192.0.2.1:8233"
            .parse()
            .expect("the test listener is valid");
        rpc.with_address_book_reader(AddressBookReader::from_entries(peers, Mainnet, listener))
    } else {
        rpc
    }
}

/// Returns the address book of the `getnodeaddresses` tests and the current time: two IPv6 and
/// two IPv4 gossiped addresses, one of them dialled 10 seconds ago.
fn node_addresses_book() -> (Vec<MetaAddr>, DateTime32) {
    let now = chrono::Utc::now();
    let now32 = DateTime32::try_from(now).expect("the current time fits in 32 bits until 2106");
    let attempted_at = Instant::now()
        .checked_sub(Duration::from_secs(10))
        .expect("the monotonic clock started more than 10 seconds ago");
    let addr = |addr: &str| -> PeerSocketAddr { addr.parse().expect("test addresses are valid") };
    let gossiped =
        |a: &str| MetaAddr::new_gossiped_meta_addr(addr(a), PeerServices::NODE_NETWORK, now32);
    let book = vec![
        gossiped("[2001:db8::2]:8233"),
        gossiped("[2001:db8::1]:8233"),
        // An address that this node dialled 10 seconds ago.
        MetaAddr::new_reconnect(addr("203.0.113.2:8233"))
            .apply_to_meta_addr(gossiped("203.0.113.2:8233"), attempted_at, now)
            .expect("an attempt applies to a gossiped address"),
        gossiped("203.0.113.1:8233"),
    ];
    (book, now32)
}

/// The default answer to `getnodeaddresses 0` over `node_addresses_book`, sorted: the book and
/// the local listener. The verbose answer is the same without the listener, sorted by address.
const NODE_ADDRESSES_ALL: [&str; 5] = [
    "192.0.2.1:8233",
    "203.0.113.1:8233",
    "203.0.113.2:8233",
    "[2001:db8::1]:8233",
    "[2001:db8::2]:8233",
];

/// Returns the socket addresses of a `getnodeaddresses` answer. The default answer is shuffled,
/// so it is sorted.
fn answer_addresses(response: GetNodeAddressesResponse) -> Vec<String> {
    let socket_addr = |address: &str, port| {
        SocketAddr::new(address.parse().expect("answers hold IP addresses"), port)
    };
    let mut addrs: Vec<SocketAddr> = match &response {
        GetNodeAddressesResponse::Default(addresses) => addresses
            .iter()
            .map(|address| socket_addr(&address.address, address.port))
            .collect(),
        GetNodeAddressesResponse::Verbose(entries) => entries
            .iter()
            .map(|entry| socket_addr(&entry.address, entry.port))
            .collect(),
    };
    if matches!(response, GetNodeAddressesResponse::Default(_)) {
        addrs.sort();
    }
    addrs.iter().map(ToString::to_string).collect()
}

/// `getnodeaddresses` handles `count` and `network` as bitcoind does, in both modes.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_getnodeaddresses() {
    let _init_guard = zebra_test::init();

    let rpc = address_book_rpc(node_addresses_book().0, true).with_verbose_node_addresses(true);
    let all = NODE_ADDRESSES_ALL.as_slice();
    let verbose_all = &all[1..];
    for (count, network, verbose, expected) in [
        (Some(0), None, None, all),
        (Some(0), None, Some(false), all),
        (Some(100), None, None, all),
        (Some(0), Some("ipv4"), None, &all[..3]),
        (Some(0), Some("IPv6"), None, &all[3..]),
        // `count` is 1 by default, and 0 means all.
        (Some(0), None, Some(true), verbose_all),
        (None, None, Some(true), &verbose_all[..1]),
        (Some(2), None, Some(true), &verbose_all[..2]),
        // `network` filters before `count` cuts.
        (Some(1), Some("IPV6"), Some(true), &verbose_all[2..3]),
        (Some(0), Some("ipv4"), Some(true), &verbose_all[..2]),
    ] {
        let response = rpc
            .get_node_addresses(count, network.map(str::to_string), verbose)
            .await
            .expect("the reader answers, and the network is known");
        let is_verbose = matches!(response, GetNodeAddressesResponse::Verbose(_));
        assert_eq!(
            (is_verbose, answer_addresses(response)),
            (
                verbose == Some(true),
                expected.iter().map(ToString::to_string).collect()
            ),
            "{count:?} {network:?} {verbose:?}"
        );
    }
}

/// `count` picks entries from the shuffled default `getnodeaddresses` answer.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_getnodeaddresses_default_count() {
    let _init_guard = zebra_test::init();

    let rpc = address_book_rpc(node_addresses_book().0, true);
    for (count, len) in [(None, 1), (Some(3), 3)] {
        let addresses = answer_addresses(
            rpc.get_node_addresses(count, None, None)
                .await
                .expect("the reader answers"),
        );
        assert_eq!(addresses.len(), len);
        assert!(addresses
            .iter()
            .all(|address| NODE_ADDRESSES_ALL.contains(&address.as_str())));
    }
}

/// Zebra has no addresses on bitcoind's other networks, and `getnodeaddresses` refuses unknown
/// networks with -8, in both modes.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_getnodeaddresses_other_networks() {
    let _init_guard = zebra_test::init();

    let rpc = address_book_rpc(node_addresses_book().0, true).with_verbose_node_addresses(true);
    for name in ["onion", "TOR", "i2p", "CJDNS"] {
        let default = rpc.get_node_addresses(Some(0), Some(name.to_string()), None);
        let verbose = rpc.get_node_addresses(Some(0), Some(name.to_string()), Some(true));
        assert_eq!(
            (default.await, verbose.await),
            (
                Ok(GetNodeAddressesResponse::Default(Vec::new())),
                Ok(GetNodeAddressesResponse::Verbose(Vec::new())),
            ),
            "{name}"
        );
    }
    for (name, verbose) in [
        ("IPv5", None),
        ("", None),
        ("IPv5", Some(true)),
        ("", Some(true)),
    ] {
        let error = rpc
            .get_node_addresses(Some(0), Some(name.to_string()), verbose)
            .await
            .expect_err("unknown networks are refused");
        assert_eq!(
            (error.code(), error.message()),
            (
                ErrorCode::ServerError(-8).code(),
                format!("Network not recognized: {name}").as_str(),
            ),
            "{verbose:?}"
        );
    }
}

/// `getnodeaddresses` converts the monotonic `last_attempt` to a wall clock time.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_getnodeaddresses_last_attempt() {
    let _init_guard = zebra_test::init();

    let (book, now32) = node_addresses_book();
    let rpc = address_book_rpc(book, true).with_verbose_node_addresses(true);
    let GetNodeAddressesResponse::Verbose(entries) = rpc
        .get_node_addresses(Some(0), None, Some(true))
        .await
        .expect("the reader answers")
    else {
        panic!("a verbose call gets the verbose answer");
    };
    let last_attempt = entries[1].last_attempt.expect("the address was dialled");
    let expected = now32.timestamp() - 10;
    assert!(
        last_attempt.abs_diff(expected) <= 1,
        "{last_attempt} {expected}"
    );
}

/// `getnodeaddresses` refuses `verbose` with -8 unless the server allows it, and checks that
/// before it reads the address book. Without an address book, it returns an internal error.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_getnodeaddresses_refusals() {
    let _init_guard = zebra_test::init();

    // If `verbose` were checked after the read, this error would be an internal error.
    let rpc = address_book_rpc(Vec::new(), false);
    let error = rpc
        .get_node_addresses(Some(0), None, Some(true))
        .await
        .expect_err("verbose is refused when the server does not allow it");
    assert_eq!(error.code(), ErrorCode::ServerError(-8).code());
    assert_eq!(
        error.message(),
        "verbose needs RPC authentication: set rpc.enable_cookie_auth, \
         or rpc.rpc_user with rpc.rpc_password_file",
    );

    for (verbose, rpc) in [
        (Some(false), rpc.clone()),
        (Some(true), rpc.with_verbose_node_addresses(true)),
    ] {
        let error = rpc
            .get_node_addresses(Some(0), None, verbose)
            .await
            .expect_err("both answers need an address book");
        assert_eq!(error.code(), ErrorCode::InternalError.code(), "{verbose:?}");
    }
}

/// `getpeerinfo` and `getnodeaddresses` keep only the ASCII letters, digits and ` .-/:` of a
/// peer's user agent, as zcashd does for `subver`, so JSON never escapes it.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_cleans_user_agents() {
    let _init_guard = zebra_test::init();

    // A quote, a backslash, parentheses, an ANSI escape sequence, U+0001 and a right-to-left
    // override, padded to the 256 bytes peers can send.
    let hostile = "/Evil\"Agent\\:1.0(x)/\u{1b}[2J\u{1}\u{202e}";
    let padding = "x".repeat(256 - hostile.len());
    let peer = MetaAddr::new_connected(
        "198.51.100.1:51734"
            .parse()
            .expect("the test address is valid"),
        &PeerServices::NODE_NETWORK,
        true,
        format!("{hostile}{padding}"),
        zebra_network::constants::CURRENT_NETWORK_PROTOCOL_VERSION,
    )
    .into_new_meta_addr(Instant::now(), DateTime32::now());
    let rpc = address_book_rpc(vec![peer], true).with_verbose_node_addresses(true);
    let expected = format!("/EvilAgent:1.0x/2J{padding}");

    let peers = rpc
        .get_peer_info()
        .await
        .expect("getpeerinfo reads the mock address book, which has no errors");
    assert_eq!(peers[0].subver(), &expected);

    let response = rpc
        .get_node_addresses(Some(0), None, Some(true))
        .await
        .expect("verbose is allowed, and the reader answers");
    let GetNodeAddressesResponse::Verbose(entries) = &response else {
        panic!("a verbose call gets the verbose answer: {response:?}");
    };
    assert_eq!(entries[0].subver.as_ref(), Some(&expected));

    let json = serde_json::to_string(&(peers, response))
        .expect("answers hold only strings, numbers and booleans");
    assert!(!json.contains('\\'), "{json}");
}

/// A full address book, with the widest value of every field and 256-byte user agents, encodes
/// to at most 3.05 MB with `verbose`.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_getnodeaddresses_verbose_size() {
    let _init_guard = zebra_test::init();

    // The widest IPv6 address, with five-digit ports.
    let ports = 60_536..=u16::MAX;
    assert_eq!(
        ports.len(),
        zebra_network::constants::MAX_ADDRS_IN_ADDRESS_BOOK
    );
    let services = PeerServices::from_bits_retain(u64::MAX);
    let version = zebra_network::Version(u32::MAX);
    // A user agent that keeps all of its 256 bytes when it is cleaned.
    let user_agent = format!("/Zebra:7.3.0/{}", "x".repeat(256 - "/Zebra:7.3.0/".len()));
    let (instant_now, now) = (Instant::now(), chrono::Utc::now());
    let now32 = DateTime32::try_from(now).expect("the current time fits in 32 bits until 2106");

    // Gossip, an attempt, a connection and a failure set every field. Then a retry as an initial
    // peer gives the longest state.
    let book = ports
        .map(|port| {
            let addr = PeerSocketAddr::from(SocketAddr::new(
                std::net::Ipv6Addr::from(u128::MAX).into(),
                port,
            ));
            [
                MetaAddr::new_reconnect(addr),
                MetaAddr::new_connected(addr, &services, false, user_agent.clone(), version),
                MetaAddr::new_errored(addr, services),
                MetaAddr::new_initial_peer(addr),
            ]
            .into_iter()
            .try_fold(
                MetaAddr::new_gossiped_meta_addr(addr, services, now32),
                |entry, change| change.apply_to_meta_addr(entry, instant_now, now),
            )
            .expect("each change applies to the entry before it")
        })
        .collect();
    let rpc = address_book_rpc(book, true).with_verbose_node_addresses(true);

    let response = rpc
        .get_node_addresses(Some(0), None, Some(true))
        .await
        .expect("verbose is allowed, and the reader answers");
    let json =
        serde_json::to_vec(&response).expect("answers hold only strings, numbers and booleans");
    let GetNodeAddressesResponse::Verbose(entries) = response else {
        panic!("a verbose call gets the verbose answer");
    };

    // The entries are alike: the first has the longest state and source, every time and a full
    // user agent.
    let widest = &entries[0];
    assert_eq!(
        (
            entries.len(),
            widest.connection_state.as_str(),
            widest.source.as_str(),
            [
                widest.last_response.is_some(),
                widest.untrusted_last_seen.is_some(),
                widest.last_attempt.is_some(),
                widest.last_failure.is_some(),
            ],
            widest.subver.as_ref().map(String::len),
        ),
        (
            zebra_network::constants::MAX_ADDRS_IN_ADDRESS_BOOK,
            "never_connected",
            "gossiped",
            [true; 4],
            Some(256),
        ),
        "{widest:?}"
    );

    // Each of these entries takes 608 bytes, about 3.04 MB in all.
    assert!(json.len() <= 3_050_000, "{} bytes", json.len());
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getblockhash() {
    let _init_guard = zebra_test::init();

    // Create a continuous chain of mainnet blocks from genesis
    let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
        .values()
        .map(|block_bytes| block_bytes.zcash_deserialize_into().unwrap())
        .collect();

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let (state, read_state, tip, _) = zebra_state::populated_state(blocks.clone(), &Mainnet).await;

    let (block_verifier_router, _, _, _) = zebra_consensus::router::init_test(
        zebra_consensus::Config::default(),
        &Mainnet,
        state.clone(),
    )
    .await;

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        state.clone(),
        Buffer::new(read_state.clone(), 1),
        block_verifier_router,
        MockSyncStatus::default(),
        tip.clone(),
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // Query the hashes using positive indexes
    for (i, block) in blocks.iter().enumerate() {
        let get_block_hash = rpc
            .get_block_hash(i.try_into().expect("usize always fits in i32"))
            .await
            .expect("We should have a GetBlockHash struct");

        assert_eq!(get_block_hash, GetBlockHashResponse(block.clone().hash()));
    }

    // Query the hashes using negative indexes
    for i in (-10..=-1).rev() {
        let get_block_hash = rpc
            .get_block_hash(i)
            .await
            .expect("We should have a GetBlockHash struct");

        assert_eq!(
            get_block_hash,
            GetBlockHashResponse(blocks[(10 + (i + 1)) as usize].hash())
        );
    }

    mempool.expect_no_requests().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getmininginfo() {
    let _init_guard = zebra_test::init();

    // Create a continuous chain of mainnet blocks from genesis
    let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
        .values()
        .map(|block_bytes| block_bytes.zcash_deserialize_into().unwrap())
        .collect();

    // Create a populated state service
    let (state, read_state, tip, _) = zebra_state::populated_state(blocks.clone(), &Mainnet).await;

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        MockService::build().for_unit_tests(),
        state.clone(),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        tip.clone(),
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    rpc.get_mining_info()
        .await
        .expect("get_mining_info call should succeed");
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getnetworksolps() {
    let _init_guard = zebra_test::init();

    // Create a continuous chain of mainnet blocks from genesis
    let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
        .values()
        .map(|block_bytes| block_bytes.zcash_deserialize_into().unwrap())
        .collect();

    // Create a populated state service
    let (state, read_state, tip, _) = zebra_state::populated_state(blocks.clone(), &Mainnet).await;

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        MockService::build().for_unit_tests(),
        state.clone(),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        tip.clone(),
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    let get_network_sol_ps_inputs = [
        // num_blocks, height, return value
        (None, None, Ok(2)),
        (Some(-4), None, Ok(2)),
        (Some(-3), Some(0), Ok(0)),
        (Some(-2), Some(-4), Ok(2)),
        (Some(-1), Some(10), Ok(2)),
        (Some(-1), Some(i32::MAX), Ok(2)),
        (Some(0), None, Ok(2)),
        (Some(0), Some(0), Ok(0)),
        (Some(0), Some(-3), Ok(2)),
        (Some(0), Some(10), Ok(2)),
        (Some(0), Some(i32::MAX), Ok(2)),
        (Some(1), None, Ok(4096)),
        (Some(1), Some(0), Ok(0)),
        (Some(1), Some(-2), Ok(4096)),
        (Some(1), Some(10), Ok(4096)),
        (Some(1), Some(i32::MAX), Ok(4096)),
        (Some(i32::MAX), None, Ok(2)),
        (Some(i32::MAX), Some(0), Ok(0)),
        (Some(i32::MAX), Some(-1), Ok(2)),
        (Some(i32::MAX), Some(10), Ok(2)),
        (Some(i32::MAX), Some(i32::MAX), Ok(2)),
    ];

    for (num_blocks_input, height_input, return_value) in get_network_sol_ps_inputs {
        let get_network_sol_ps_result =
            rpc.get_network_sol_ps(num_blocks_input, height_input).await;
        assert_eq!(
            get_network_sol_ps_result, return_value,
            "get_network_sol_ps({num_blocks_input:?}, {height_input:?}) result\n\
             should be {return_value:?},\n\
             got: {get_network_sol_ps_result:?}"
        );
    }
}

/// A future height must use the tip's averaging window, not a future upgrade's window.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_getnetworksolps_uses_the_effective_height() {
    let _init_guard = zebra_test::init();
    tokio::time::timeout(Duration::from_secs(60), async {
        let network = testnet::Parameters::build()
            .with_slow_start_interval(zebra_chain::block::Height::MIN)
            .with_activation_heights(testnet::ConfiguredActivationHeights {
                before_overwinter: Some(1),
                nu7: Some(121),
                ..Default::default()
            })
            .unwrap()
            .with_funding_streams(vec![])
            .to_network()
            .unwrap();

        let mut blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_TESTNET_BLOCKS
            .values()
            .take(2)
            .map(|bytes| bytes.zcash_deserialize_into().unwrap())
            .collect();
        // Extend the checkpoint fixture with fast recent blocks and slow older blocks, so
        // a 17-block estimate is observably different from a 102-block estimate.
        for height in 2..=120 {
            let mut block = (*blocks[1]).clone();
            let header = Arc::make_mut(&mut block.header);
            let parent = blocks.last().unwrap();
            header.previous_block_hash = parent.hash();
            header.time =
                parent.header.time + chrono::Duration::seconds(if height > 103 { 1 } else { 100 });
            let mut inputs = block.transactions[0].inputs();
            let zebra_chain::transparent::Input::Coinbase {
                height: input_height,
                ..
            } = &mut inputs[0]
            else {
                panic!("fixture starts with a coinbase")
            };
            *input_height = Height(height);
            block.transactions[0] = Arc::new(
                (*block.transactions[0])
                    .clone()
                    .with_transparent_inputs(inputs),
            );
            blocks.push(Arc::new(block));
        }

        let (state, read_state, tip, _) = zebra_state::populated_state(blocks, &network).await;
        let (_tx, rx) = tokio::sync::watch::channel(None);
        let (rpc, _) = RpcImpl::new(
            network,
            Default::default(),
            Default::default(),
            "0.0.1",
            "RPC test",
            MockService::build().for_unit_tests(),
            state,
            Buffer::new(read_state, 1),
            MockService::build().for_unit_tests(),
            MockSyncStatus::default(),
            tip,
            MockAddressBookPeers::default(),
            rx,
            None,
        );
        let recent = rpc.get_network_sol_ps(Some(17), Some(120)).await.unwrap();
        let long = rpc.get_network_sol_ps(Some(102), Some(120)).await.unwrap();
        assert!(
            recent > long,
            "the fixture must distinguish the two windows"
        );
        for height in [None, Some(-1), Some(120), Some(121), Some(i32::MAX)] {
            for num_blocks in [0, -1] {
                assert_eq!(
                    rpc.get_network_sol_ps(Some(num_blocks), height)
                        .await
                        .unwrap(),
                    recent
                );
            }
        }
        assert_eq!(
            rpc.get_network_sol_ps(Some(102), Some(121)).await.unwrap(),
            long
        );
        assert_eq!(rpc.get_network_sol_ps(Some(0), Some(0)).await.unwrap(), 0);
    })
    .await
    .expect("solution-rate regression must not stall");
}

/// A state estimate that exceeds the RPC's integer width must return an error, not panic.
#[tokio::test]
async fn rpc_getnetworksolps_rejects_unrepresentable_rates() {
    let _init_guard = zebra_test::init();
    tokio::time::timeout(Duration::from_secs(10), async {
        for rate in [u128::from(u64::MAX), u128::from(u64::MAX) + 1] {
            let read_state = tower::service_fn(move |request| async move {
                assert!(matches!(request, ReadRequest::SolutionRate { .. }));
                Ok::<_, BoxError>(ReadResponse::SolutionRate(Some(rate)))
            });
            let (_tx, rx) = tokio::sync::watch::channel(None);
            let (rpc, _) = RpcImpl::new(
                Mainnet,
                Default::default(),
                Default::default(),
                "0.0.1",
                "RPC test",
                MockService::build().for_unit_tests(),
                MockService::build().for_unit_tests(),
                read_state,
                MockService::build().for_unit_tests(),
                MockSyncStatus::default(),
                NoChainTip,
                MockAddressBookPeers::default(),
                rx,
                None,
            );
            let result = rpc.get_network_sol_ps(None, None).await;
            if rate == u128::from(u64::MAX) {
                assert_eq!(result.unwrap(), u64::MAX);
            } else {
                assert_eq!(
                    result
                        .expect_err("unrepresentable rates must return an RPC error")
                        .code(),
                    i32::from(server::error::LegacyCode::Misc),
                );
            }
        }
    })
    .await
    .expect("solution-rate conversion must not stall");
}

/// Builds the shared NSM activation fixture with a zero seed and the required funding recipients.
fn nsm_test_network(
    height: Height,
    recipients: Vec<testnet::ConfiguredFundingStreamRecipient>,
) -> Network {
    Parameters::build()
        .with_slow_start_interval(Height::MIN)
        .with_initial_nsm_value_balance(Amount::zero())
        .with_activation_heights(testnet::ConfiguredActivationHeights {
            canopy: Some(1),
            nu5: Some(2),
            nu6: Some(3),
            nu6_1: Some(4),
            nu6_2: Some(5),
            nu6_3: Some(6),
            nu7: Some(height.0),
            ..Default::default()
        })
        .unwrap()
        .with_nsm_reissuance_height(height)
        .with_funding_streams(vec![testnet::ConfiguredFundingStreams {
            height_range: Some(height..Height(1_010)),
            recipients: Some(recipients),
        }])
        .to_network()
        .unwrap()
}

/// Mandatory payouts must use the proposal parent's reserve before transaction verification.
#[tokio::test]
async fn rpc_proposal_rejects_invalid_subsidy_before_verification() {
    use types::get_block_template::{
        proposal::proposal_block_from_template, BlockProposalResponse,
    };
    use zebra_chain::parameters::{
        subsidy::{
            scheduled_block_subsidy, subsidy_is_valid, CoinbaseTransactionError, SubsidyError,
        },
        testnet::ConfiguredFundingStreamRecipient,
    };

    let _init_guard = zebra_test::init();
    tokio::time::timeout(Duration::from_secs(10), async {
        let height = Height(1_000);
        let network = nsm_test_network(
            height,
            vec![ConfiguredFundingStreamRecipient::new_for(
                FundingStreamReceiver::MajorGrants,
            )],
        );
        let parent_hash = Hash([1; 32]);
        let template = template_extending(&network, height.previous().unwrap(), parent_hash);
        let proposal = proposal_block_from_template(&template, None, &network).unwrap();
        let scheduled = scheduled_block_subsidy(height, &network).unwrap();
        let mut funded_pools = ValueBalance::zero();
        funded_pools.set_nsm_amount(10_000_000_000u64.try_into().unwrap());
        let contextual_subsidy = zebra_chain::parameters::subsidy::block_subsidy_with_parent_pools(
            height, &network, funded_pools,
        )
        .unwrap();
        subsidy_is_valid(&proposal, &network, scheduled).unwrap();
        assert_eq!(
            subsidy_is_valid(&proposal, &network, contextual_subsidy),
            Err(CoinbaseTransactionError::Subsidy(SubsidyError::FundingStreamNotFound)),
        );

        for (tip_height, tip_hash, chain_value_pools, should_verify, forged_height) in [
            (height.previous().unwrap(), parent_hash, funded_pools, false, false),
            (height.previous().unwrap(), Hash([2; 32]), ValueBalance::zero(), false, false),
            (height, parent_hash, ValueBalance::zero(), false, false),
            (height.previous().unwrap(), parent_hash, ValueBalance::zero(), true, false),
            // The header has the live parent, but the coinbase claims a pre-reissuance height.
            (height, parent_hash, ValueBalance::zero(), false, true),
        ] {
            let proposal = if forged_height {
                let template = template_extending(
                    &network,
                    height.previous().unwrap().previous().unwrap(),
                    parent_hash,
                );
                proposal_block_from_template(&template, None, &network).unwrap()
            } else {
                proposal.clone()
            };
            let chain_info = GetBlockTemplateChainInfo {
                tip_height,
                tip_hash,
                chain_value_pools,
                expected_difficulty: template.bits,
                cur_time: template.cur_time,
                min_time: template.min_time,
                max_time: template.max_time,
                chain_history_root: fake_history_tree(&network).hash(),
            };
            let read_state = tower::service_fn(move |request| {
                assert!(matches!(request, ReadRequest::ChainInfo));
                std::future::ready(Ok::<_, BoxError>(ReadResponse::ChainInfo(chain_info.clone())))
            });
            let verifier_calls = Arc::new(AtomicUsize::new(0));
            let calls = verifier_calls.clone();
            let verifier = tower::service_fn(move |request| {
                let zebra_consensus::Request::CheckProposal(block) = request else {
                    panic!("proposal RPC must not commit blocks")
                };
                calls.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok::<_, BoxError>(block.hash()))
            });
            let (_tx, rx) = tokio::sync::watch::channel(None);
            let (mock_tip, tip_sender) = MockChainTip::new();
            tip_sender.send_best_tip_height(tip_height);
            tip_sender.send_best_tip_hash(tip_hash);
            tip_sender.send_best_tip_block_time(chrono::Utc::now());
            let mut sync_status = MockSyncStatus::default();
            sync_status.set_is_close_to_tip(true);
            let (rpc, _) = RpcImpl::new(
                network.clone(),
                Default::default(),
                Default::default(),
                "0.0.1",
                "RPC test",
                MockService::build().for_unit_tests(),
                MockService::build().for_unit_tests(),
                read_state,
                verifier,
                sync_status,
                mock_tip,
                MockAddressBookPeers::default(),
                rx,
                None,
            );
            let response = rpc
                .get_block_template(Some(GetBlockTemplateParameters {
                    mode: GetBlockTemplateRequestMode::Proposal,
                    data: Some(HexData(proposal.zcash_serialize_to_vec().unwrap())),
                    ..Default::default()
                }))
                .await
                .unwrap();
            assert_eq!(
                verifier_calls.load(Ordering::SeqCst),
                usize::from(should_verify),
                "only payouts validated against the proposal parent may reach transaction verification",
            );
            if should_verify {
                assert_eq!(
                    response,
                    GetBlockTemplateResponse::ProposalMode(BlockProposalResponse::Valid),
                );
            } else {
                assert!(matches!(
                    response,
                    GetBlockTemplateResponse::ProposalMode(BlockProposalResponse::Rejected(_)),
                ));
            }
        }
    })
    .await
    .expect("proposal preflight must not stall");
}

/// Invalid external heights must fail identically with and without reserve-dependent subsidies.
#[tokio::test]
async fn rpc_getblocksubsidy_rejects_out_of_range_heights() {
    let _init_guard = zebra_test::init();
    for network in [Mainnet, nsm_test_network(Height(1_000), Vec::new())] {
        let read_state = tower::service_fn(|_| {
            std::future::ready(Err::<ReadResponse, BoxError>(
                "unexpected state access".into(),
            ))
        });
        let (_tx, rx) = tokio::sync::watch::channel(None);
        let (rpc, _) = RpcImpl::new(
            network,
            Default::default(),
            Default::default(),
            "0.0.1",
            "RPC test",
            MockService::build().for_unit_tests(),
            MockService::build().for_unit_tests(),
            read_state,
            MockService::build().for_unit_tests(),
            MockSyncStatus::default(),
            NoChainTip,
            MockAddressBookPeers::default(),
            rx,
            None,
        );
        for height in [Height::MAX.0 + 1, u32::MAX] {
            assert_eq!(
                rpc.get_block_subsidy(Some(height))
                    .await
                    .unwrap_err()
                    .code(),
                i32::from(server::error::LegacyCode::InvalidParameter),
            );
        }
    }
}

/// Historical RPC rewards and same-height templates must use the parent's reserve, including
/// the funding and deferred shares. Missing future parents must not become zero-reserve forecasts.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_nsm_subsidy_and_same_height_templates_follow_parent_reserve() {
    use types::get_block_template::{BlockTemplateResponse, MinerParams};
    use types::long_poll::LongPollInput;
    use zebra_chain::parameters::{
        subsidy::scheduled_block_subsidy, testnet::ConfiguredFundingStreamRecipient,
    };

    let _init_guard = zebra_test::init();
    tokio::time::timeout(Duration::from_secs(60), async {
        let height = Height(1_000);
        let network = nsm_test_network(
            height.previous().unwrap(),
            vec![
                ConfiguredFundingStreamRecipient::new_for(FundingStreamReceiver::MajorGrants),
                ConfiguredFundingStreamRecipient {
                    receiver: FundingStreamReceiver::Deferred,
                    numerator: 12,
                    addresses: None,
                },
            ],
        );
        let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
        let mut read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
        let (_tx, rx) = tokio::sync::watch::channel(None);
        let (rpc, _) = RpcImpl::new(
            network.clone(),
            Default::default(),
            Default::default(),
            "0.0.1",
            "RPC test",
            MockService::build().for_unit_tests(),
            state,
            Buffer::new(read_state.clone(), 1),
            MockService::build().for_unit_tests(),
            MockSyncStatus::default(),
            NoChainTip,
            MockAddressBookPeers::default(),
            rx,
            None,
        );
        let miner = MinerParams::from(Address::from(TransparentAddress::PublicKeyHash([0x7e; 20])));
        let cache = CoinbaseCache::default();
        let scheduled = scheduled_block_subsidy(height, &network)
            .unwrap()
            .zatoshis();
        for (reserve, additional, parent_hash) in [
            (10_000_000_000u64, 1_375, Hash([1; 32])),
            (20_000_000_000u64, 2_750, Hash([2; 32])),
        ] {
            let mut pools = ValueBalance::zero();
            pools.set_nsm_amount(reserve.try_into().unwrap());
            let response = async {
                read_state
                    .expect_request(ReadRequest::BlockInfo(Height(999).into()))
                    .await
                    .respond(ReadResponse::BlockInfo(Some(BlockInfo::new(pools, 0))));
            };
            let (subsidy, ()) = tokio::join!(rpc.get_block_subsidy(Some(height.0)), response);
            let subsidy = subsidy.unwrap();
            let total = scheduled + additional;
            let funding = total * 8 / 100;
            let deferred = total * 12 / 100;
            let miner_reward = total - funding - deferred;
            assert_eq!(subsidy.total_block_subsidy().zatoshis(), total);
            assert_eq!(subsidy.funding_streams_total().zatoshis(), funding);
            assert_eq!(subsidy.lockbox_total().zatoshis(), deferred);
            assert_eq!(subsidy.miner().zatoshis(), miner_reward);

            let chain_info = GetBlockTemplateChainInfo {
                tip_height: Height(999),
                tip_hash: parent_hash,
                chain_value_pools: pools,
                expected_difficulty: CompactDifficulty::from(ExpandedDifficulty::from(U256::one())),
                cur_time: DateTime32::from(1654008617),
                min_time: DateTime32::from(1654008606),
                max_time: DateTime32::from(1654008728),
                chain_history_root: fake_history_tree(&Mainnet).hash(),
            };
            let long_poll_id = LongPollInput::new(
                chain_info.tip_height,
                parent_hash,
                chain_info.max_time,
                std::iter::empty(),
            )
            .generate_id();
            let _ = types::get_block_template::zip317::select_mempool_transactions(
                &network,
                height,
                &miner,
                Vec::new(),
                Default::default(),
                Some(&cache),
                Some(pools.nsm_amount()),
            );
            let make_template = |fees: i64| {
                let mut transaction = Mainnet
                    .unmined_transactions_in_blocks(..)
                    .find(|tx| !tx.transaction.transaction.is_coinbase())
                    .unwrap();
                transaction.miner_fee = fees.try_into().unwrap();
                BlockTemplateResponse::new_internal(
                    &network,
                    &cache,
                    &miner,
                    &chain_info,
                    long_poll_id,
                    vec![(0, transaction)],
                    None,
                )
                .unwrap()
            };
            // Three and four zatoshis have the same miner share. Returning to three exercises
            // a cached response without confusing the gross fee with the coinbase payout.
            for fees in [0, 3, 4, 3] {
                let template = make_template(fees);
                let coinbase: Transaction = template
                    .coinbase_txn
                    .data
                    .as_ref()
                    .zcash_deserialize_into()
                    .unwrap();
                let mut values: Vec<_> = coinbase
                    .outputs()
                    .iter()
                    .map(|output| output.value.zatoshis())
                    .collect();
                values.sort();
                assert_eq!(values, vec![funding, miner_reward + fees - fees * 60 / 100]);
                let reported_fees = template
                    .transactions
                    .iter()
                    .map(|transaction| transaction.fee.zatoshis())
                    .sum::<i64>();
                assert_eq!(reported_fees, fees);
                assert_eq!(
                    template.coinbase_txn.fee.zatoshis(),
                    -(fees - fees * 60 / 100)
                );
                assert_eq!(template.mutable, ["time"]);
            }
        }

        let missing_parent = async {
            read_state
                .expect_request(ReadRequest::BlockInfo(Height(1_001).into()))
                .await
                .respond(ReadResponse::BlockInfo(None));
        };
        let (future, ()) = tokio::join!(rpc.get_block_subsidy(Some(1_002)), missing_parent);
        assert_eq!(
            future.unwrap_err().code(),
            i32::from(server::error::LegacyCode::Misc)
        );
    })
    .await
    .expect("NSM RPC regression must not stall");
}

#[test]
fn getblocktemplate_mutations_preserve_coinbase_balance() {
    use zebra_chain::{
        amount::DeferredPoolBalanceChange,
        parameters::subsidy::{
            funding_stream_values, miner_fees_are_valid, scheduled_block_subsidy,
            CoinbaseTransactionError, FundingStreamReceiver::Deferred, SubsidyError,
        },
    };

    let _init_guard = zebra_test::init();
    let height = NetworkUpgrade::Nu6.activation_height(&Mainnet).unwrap();
    let template = template_extending(&Mainnet, height.previous().unwrap(), Hash([1; 32]));
    let coinbase: Transaction = template
        .coinbase_txn
        .data
        .as_ref()
        .zcash_deserialize_into()
        .unwrap();
    let subsidy = scheduled_block_subsidy(height, &Mainnet).unwrap();
    let deferred = funding_stream_values(height, &Mainnet, subsidy).unwrap();
    let deferred = DeferredPoolBalanceChange::new(deferred[&Deferred].constrain().unwrap());

    miner_fees_are_valid(
        &coinbase,
        height,
        Amount::zero(),
        subsidy,
        deferred,
        &Mainnet,
    )
    .unwrap();
    assert!(matches!(
        miner_fees_are_valid(
            &coinbase,
            height,
            1.try_into().unwrap(),
            subsidy,
            deferred,
            &Mainnet
        ),
        Err(CoinbaseTransactionError::Subsidy(
            SubsidyError::InvalidMinerFees
        )),
    ));
    // A required coinbase cannot be kept valid by changing its fees or parent independently.
    assert!(template.coinbase_txn.required);
    assert_eq!(template.mutable, ["time"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn getblocktemplate() {
    let _init_guard = zebra_test::init();

    // TODO Run the test with all possible network types.
    let net = Network::Mainnet;

    // TODO Run the test with all address types supported for mining.
    let addr = ZcashAddress::from_transparent_p2pkh(
        NetworkType::from(NetworkKind::from(&net)),
        [0x7e; 20],
    );

    gbt_with(net, addr).await;
}

async fn gbt_with(net: Network, addr: ZcashAddress) {
    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    let mut mock_sync_status = MockSyncStatus::default();
    mock_sync_status.set_is_close_to_tip(true);

    let mining_conf = crate::config::mining::Config {
        miner_address: Some(addr.clone()),
        extra_coinbase_data: None,
        miner_memo: None,
        internal_miner: true,
    };

    // nu5 block height
    let fake_tip_height = NetworkUpgrade::Nu5
        .activation_height(&net)
        .expect("nu5 activation height");
    // nu5 block hash
    let fake_tip_hash =
        Hash::from_hex("0000000000d723156d9b65ffcf4984da7a19675ed7e2f06d9e5d5188af087bf8").unwrap();
    //  nu5 block time + 1
    let fake_min_time = DateTime32::from(1654008606);
    // nu5 block time + 12
    let fake_cur_time = DateTime32::from(1654008617);
    // nu5 block time + 123
    let fake_max_time = DateTime32::from(1654008728);
    let fake_difficulty = CompactDifficulty::from(ExpandedDifficulty::from(U256::one()));

    let (mock_tip, mock_tip_sender) = MockChainTip::new();
    mock_tip_sender.send_best_tip_height(fake_tip_height);
    mock_tip_sender.send_best_tip_hash(fake_tip_hash);
    mock_tip_sender.send_best_tip_block_time(chrono::Utc::now());

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        net.clone(),
        mining_conf,
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        state.clone(),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        mock_sync_status.clone(),
        mock_tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // Fake the ChainInfo response
    let make_mock_read_state_request_handler = || {
        let mut read_state = read_state.clone();

        async move {
            read_state
                .expect_request_that(|req| matches!(req, ReadRequest::ChainInfo))
                .await
                .respond(ReadResponse::ChainInfo(GetBlockTemplateChainInfo {
                    expected_difficulty: fake_difficulty,
                    tip_height: fake_tip_height,
                    tip_hash: fake_tip_hash,
                    cur_time: fake_cur_time,
                    min_time: fake_min_time,
                    max_time: fake_max_time,
                    chain_history_root: fake_history_tree(&Mainnet).hash(),
                    chain_value_pools: Default::default(),
                }));
        }
    };

    let make_mock_mempool_request_handler = |transactions, last_seen_tip_hash| {
        let mut mempool = mempool.clone();
        async move {
            mempool
                .expect_request(mempool::Request::FullTransactions)
                .await
                .respond(mempool::Response::FullTransactions {
                    transactions,
                    transaction_dependencies: Default::default(),
                    last_seen_tip_hash,
                });
        }
    };

    let get_block_template_fut = rpc.get_block_template(None);
    let (get_block_template, ..) = tokio::join!(
        get_block_template_fut,
        make_mock_mempool_request_handler(vec![], fake_tip_hash),
        make_mock_read_state_request_handler(),
    );

    let GetBlockTemplateResponse::TemplateMode(get_block_template) =
        get_block_template.expect("unexpected error in getblocktemplate RPC call")
    else {
        panic!(
            "this getblocktemplate call without parameters should return the `TemplateMode` variant of the response"
        )
    };

    let coinbase_addr = ZcashAddress::from(
        Transaction::zcash_deserialize(get_block_template.coinbase_txn.data.as_ref())
            .expect("coinbase transaction data should be deserializable")
            .outputs()
            .first()
            .expect("coinbase tx should have at least one output")
            .address(&net)
            .expect("coinbase tx output should have an address"),
    );

    assert_eq!(coinbase_addr, addr);

    assert_eq!(get_block_template.capabilities, CAPABILITIES_FIELD.to_vec());
    assert_eq!(get_block_template.version, ZCASH_BLOCK_VERSION);
    assert!(get_block_template.transactions.is_empty());
    assert_eq!(
        get_block_template.target,
        ExpandedDifficulty::from_hex(
            "0000000000000000000000000000000000000000000000000000000000000001"
        )
        .expect("test vector is valid")
    );
    assert_eq!(get_block_template.min_time, fake_min_time);
    assert_eq!(get_block_template.nonce_range, NONCE_RANGE_FIELD);
    assert_eq!(get_block_template.sigop_limit, MAX_BLOCK_SIGOPS);
    assert_eq!(get_block_template.size_limit, MAX_BLOCK_BYTES);
    assert_eq!(get_block_template.cur_time, fake_cur_time);
    assert_eq!(
        get_block_template.bits,
        CompactDifficulty::from_hex("01010000").expect("test vector is valid")
    );
    assert_eq!(get_block_template.height, 1687105); // nu5 height
    assert_eq!(get_block_template.max_time, fake_max_time);

    // Coinbase transaction checks.
    assert!(get_block_template.coinbase_txn.required);
    assert!(!get_block_template.coinbase_txn.data.as_ref().is_empty());
    assert_eq!(get_block_template.coinbase_txn.depends.len(), 0);

    let taddr = Address::try_from_zcash_address(&net, addr.clone())
        .expect("address should be convertible")
        .to_transparent_address()
        .expect("address should have a transparent component");

    if matches!(taddr, TransparentAddress::PublicKeyHash(_)) {
        // there is one sig operation if miner address is p2pkh.
        assert_eq!(get_block_template.coinbase_txn.sigops, 1);
    } else {
        // everything in the coinbase is p2sh.
        assert_eq!(get_block_template.coinbase_txn.sigops, 0);
    }

    // Coinbase transaction checks for empty blocks.
    assert_eq!(
        get_block_template.coinbase_txn.fee,
        Amount::<NonNegative>::zero()
    );

    mock_tip_sender.send_best_tip_block_time(chrono::Utc::now() - chrono::Duration::hours(3));
    let get_block_template_sync_error = rpc
        .get_block_template(None)
        .await
        .expect_err("a stale tip must reject mining requests");

    assert_eq!(
        get_block_template_sync_error.code(),
        ErrorCode::ServerError(-10).code()
    );

    mock_sync_status.set_is_close_to_tip(false);

    mock_tip_sender.send_best_tip_block_time(chrono::Utc::now());
    let get_block_template_sync_error = rpc
        .get_block_template(None)
        .await
        .expect_err("needs an error when syncer is not close to tip");

    assert_eq!(
        get_block_template_sync_error.code(),
        ErrorCode::ServerError(-10).code()
    );

    mock_tip_sender.send_best_tip_block_time(chrono::Utc::now() - chrono::Duration::hours(3));
    let get_block_template_sync_error = rpc
        .get_block_template(None)
        .await
        .expect_err("a stale tip and unsynced node must reject mining requests");

    assert_eq!(
        get_block_template_sync_error.code(),
        ErrorCode::ServerError(-10).code()
    );

    let get_block_template_sync_error = rpc
        .get_block_template(Some(GetBlockTemplateParameters {
            mode: GetBlockTemplateRequestMode::Proposal,
            ..Default::default()
        }))
        .await
        .expect_err("needs an error when called in proposal mode without data");

    assert_eq!(
        get_block_template_sync_error.code(),
        ErrorCode::InvalidParams.code()
    );

    let get_block_template_sync_error = rpc
        .get_block_template(Some(GetBlockTemplateParameters {
            data: Some(HexData("".into())),
            ..Default::default()
        }))
        .await
        .expect_err("needs an error when passing in block data in template mode");

    assert_eq!(
        get_block_template_sync_error.code(),
        ErrorCode::InvalidParams.code()
    );

    // The long poll id is valid, so it returns a state error instead
    let get_block_template_sync_error = rpc
        .get_block_template(Some(GetBlockTemplateParameters {
            // This must parse as a LongPollId.
            // It must be the correct length and have hex/decimal digits.
            long_poll_id: Some(
                "0".repeat(LONG_POLL_ID_LENGTH)
                    .parse()
                    .expect("unexpected invalid LongPollId"),
            ),
            ..Default::default()
        }))
        .await
        .expect_err("needs an error when the state is empty");

    assert_eq!(
        get_block_template_sync_error.code(),
        ErrorCode::ServerError(-10).code()
    );

    // Try getting mempool transactions with a different tip hash

    let tx = Arc::new(Transaction::test_v1(
        vec![],
        vec![],
        transaction::LockTime::unlocked(),
    ));

    let unmined_tx = UnminedTx {
        transaction: tx.clone(),
        id: tx.unmined_id(),
        size: tx.zcash_serialized_size(),
        conventional_fee: 0.try_into().unwrap(),
    };

    let conventional_actions = zip317::conventional_actions(&unmined_tx.transaction);

    let verified_unmined_tx = VerifiedUnminedTx {
        transaction: unmined_tx,
        miner_fee: 0.try_into().unwrap(),
        legacy_sigop_count: 0,
        p2sh_sigop_count: 0,
        conventional_actions,
        unpaid_actions: 0,
        fee_weight_ratio: 1.0,
        time: None,
        height: None,
        spent_outputs: std::sync::Arc::new(vec![]),
    };

    let next_fake_tip_hash =
        Hash::from_hex("0000000000b6a5024aa412120b684a509ba8fd57e01de07bc2a84e4d3719a9f1").unwrap();

    mock_sync_status.set_is_close_to_tip(true);

    mock_tip_sender.send_best_tip_block_time(chrono::Utc::now());

    let (get_block_template, ..) = tokio::join!(
        rpc.get_block_template(None),
        make_mock_mempool_request_handler(vec![verified_unmined_tx], next_fake_tip_hash),
        make_mock_read_state_request_handler(),
    );

    let GetBlockTemplateResponse::TemplateMode(get_block_template) =
        get_block_template.expect("unexpected error in getblocktemplate RPC call")
    else {
        panic!(
            "this getblocktemplate call without parameters should return the `TemplateMode` variant of the response"
        )
    };

    // mempool transactions should be omitted if the tip hash in the GetChainInfo response from the state
    // does not match the `last_seen_tip_hash` in the FullTransactions response from the mempool.
    assert!(get_block_template.transactions.is_empty());

    // Simulate a state snapshot captured before a backwards wall-clock adjustment.
    // Its cur_time still fits, but its advertised maximum no longer does.
    let mut rollback_state = read_state.clone();
    let (rollback_result, ..) = tokio::join!(
        rpc.get_block_template(None),
        make_mock_mempool_request_handler(vec![], fake_tip_hash),
        async {
            rollback_state
                .expect_request(ReadRequest::ChainInfo)
                .await
                .respond(ReadResponse::ChainInfo(GetBlockTemplateChainInfo {
                    expected_difficulty: fake_difficulty,
                    chain_value_pools: Default::default(),
                    tip_height: fake_tip_height,
                    tip_hash: fake_tip_hash,
                    cur_time: fake_cur_time,
                    min_time: fake_min_time,
                    max_time: DateTime32::now()
                        .saturating_add(zebra_chain::serialization::Duration32::from_hours(3)),
                    chain_history_root: fake_history_tree(&Mainnet).hash(),
                }));
        },
    );
    assert_eq!(
        rollback_result
            .expect_err("the whole range must fit the current clock bound")
            .code(),
        i32::from(server::error::LegacyCode::Misc),
    );

    mempool.expect_no_requests().await;
}

/// Checks that `getblocktemplate` answers from the template precomputed by the block template
/// updater task after validating the state tip, without reading the mempool, and that it never
/// answers with a template for a stale chain tip.
#[tokio::test(flavor = "multi_thread")]
async fn getblocktemplate_precomputed() {
    let _init_guard = zebra_test::init();

    let net = Network::Mainnet;

    // The updater task only queries the mocks every few seconds, so the responder tasks below have
    // to wait for much longer than the default request delay.
    let request_delay = Duration::from_secs(30);
    let mempool: MockService<_, _, _, BoxError> = MockService::build()
        .with_max_request_delay(request_delay)
        .for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let read_state: MockService<_, _, _, BoxError> = MockService::build()
        .with_max_request_delay(request_delay)
        .for_unit_tests();

    let mut block_verifier_router: MockService<_, _, _, BoxError> = MockService::build()
        .with_max_request_delay(request_delay)
        .for_unit_tests();

    let mut mock_sync_status = MockSyncStatus::default();
    mock_sync_status.set_is_close_to_tip(true);

    let mining_conf = mining::Config {
        miner_address: Some(ZcashAddress::from_transparent_p2pkh(
            NetworkType::from(NetworkKind::from(&net)),
            [0x7e; 20],
        )),
        extra_coinbase_data: None,
        miner_memo: None,
        internal_miner: false,
    };

    let tip_height = NetworkUpgrade::Nu5
        .activation_height(&net)
        .expect("nu5 activation height");
    let tip_hash =
        Hash::from_hex("0000000000d723156d9b65ffcf4984da7a19675ed7e2f06d9e5d5188af087bf8").unwrap();

    let (mock_tip, mock_tip_sender) = MockChainTip::new();
    mock_tip_sender.send_best_tip_height(tip_height);
    mock_tip_sender.send_best_tip_hash(tip_hash);
    mock_tip_sender.send_best_tip_block_time(chrono::Utc::now());

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        net.clone(),
        mining_conf,
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        state.clone(),
        Buffer::new(read_state.clone(), 1),
        block_verifier_router.clone(),
        mock_sync_status,
        mock_tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // Answers the updater task's state and mempool requests for a chain tip, until the returned
    // tasks are aborted. `ReadRequest::Tip` and `ReadRequest::ChainInfo` always report the same
    // tip, like the state does: both read the same non-finalized state channel.
    let spawn_responders = |tip_height: Height, tip_hash: Hash| {
        let mut read_state = read_state.clone();
        let mut mempool = mempool.clone();
        let chain_history_root = fake_history_tree(&net).hash();

        let read_state_responder = tokio::spawn(async move {
            loop {
                read_state
                    .expect_request_that(|_| true)
                    .await
                    .respond_with(move |req| match req {
                        ReadRequest::ChainInfo => {
                            ReadResponse::ChainInfo(GetBlockTemplateChainInfo {
                                expected_difficulty: CompactDifficulty::from(
                                    ExpandedDifficulty::from(U256::one()),
                                ),
                                tip_height,
                                tip_hash,
                                cur_time: DateTime32::from(1654008617),
                                min_time: DateTime32::from(1654008606),
                                max_time: DateTime32::from(1654008728),
                                chain_history_root,
                                chain_value_pools: Default::default(),
                            })
                        }
                        ReadRequest::Tip => ReadResponse::Tip(Some((tip_height, tip_hash))),
                        ReadRequest::MiningCandidate => ReadResponse::MiningCandidate(None),
                        ReadRequest::MiningCandidateChanges => {
                            ReadResponse::MiningCandidateChanges(Default::default())
                        }
                        other => panic!("unexpected read state request: {other:?}"),
                    });
            }
        });

        let mempool_responder = tokio::spawn(async move {
            loop {
                mempool
                    .expect_request(mempool::Request::FullTransactions)
                    .await
                    .respond(mempool::Response::FullTransactions {
                        transactions: vec![],
                        transaction_dependencies: Default::default(),
                        last_seen_tip_hash: tip_hash,
                    });
            }
        });

        (read_state_responder, mempool_responder)
    };

    let (read_state_responder, mempool_responder) = spawn_responders(tip_height, tip_hash);

    let updater = rpc
        .spawn_block_template_updater(&zebra_node_services::mempool::MempoolTxSubscriber::new(
            tokio::sync::broadcast::channel(1).0,
        ))
        .expect("mining is configured");

    // Wait for the updater task to precompute a template for the mock chain tip.
    let template_cache = rpc
        .gbt
        .template_cache()
        .expect("the miner params were not overridden")
        .clone();

    tokio::time::timeout(Duration::from_secs(30), async {
        let mut templates = template_cache.subscribe();
        while template_cache
            .template_for_tip(tip_hash, &net, DateTime32::now())
            .is_none()
        {
            templates.changed().await;
        }
    })
    .await
    .expect("the updater task should precompute a template for the chain tip");

    // Each published template is validated as a block proposal, so the block verifier doesn't
    // validate it again when a miner submits it with a proof of work.
    block_verifier_router
        .expect_request_that(|request| {
            matches!(request, zebra_consensus::Request::CheckProposal(proposal)
                if proposal.header.previous_block_hash == tip_hash)
        })
        .await
        .respond(Hash([0; 32]));

    // The RPC validates the tip against the state, then must answer from the precomputed template:
    // the mempool never responds again, so selecting transactions for a fresh template would block
    // forever. An aborted responder can still claim a request until it stops, so wait for it.
    mempool_responder.abort();
    let _ = mempool_responder.await;

    let template = tokio::time::timeout(Duration::from_secs(1), rpc.get_block_template(None))
        .await
        .expect("getblocktemplate should answer without reading the mempool")
        .expect("getblocktemplate should succeed")
        .try_into_template()
        .expect("getblocktemplate without parameters should return a template");

    assert_eq!(template.previous_block_hash, tip_hash);
    assert_eq!(template.height, tip_height.0 + 1);
    // `submit_old` is only set for long polling clients.
    assert_eq!(template.submit_old, None);

    // After the chain tip changes, the RPC must answer with a template for the new tip, and never
    // with the precomputed template for the tip that Zebra has already extended.
    let next_tip_height = tip_height.next().expect("height is below Height::MAX");
    let next_tip_hash =
        Hash::from_hex("0000000000b6a5024aa412120b684a509ba8fd57e01de07bc2a84e4d3719a9f1").unwrap();

    read_state_responder.abort();
    let _ = read_state_responder.await;

    let (read_state_responder, mempool_responder) =
        spawn_responders(next_tip_height, next_tip_hash);

    mock_tip_sender.send_best_tip_height(next_tip_height);
    mock_tip_sender.send_best_tip_hash(next_tip_hash);

    let template = tokio::time::timeout(Duration::from_secs(10), rpc.get_block_template(None))
        .await
        .expect("getblocktemplate should answer after a chain tip change")
        .expect("getblocktemplate should succeed")
        .try_into_template()
        .expect("getblocktemplate without parameters should return a template");

    assert_eq!(
        template.previous_block_hash, next_tip_hash,
        "getblocktemplate must not return a template for a tip that Zebra has already extended",
    );
    assert_eq!(template.height, next_tip_height.0 + 1);

    read_state_responder.abort();
    mempool_responder.abort();
    updater.abort();
}

/// Checks that a long polling client waits, instead of being handed a template immediately on
/// every call.
///
/// Long polling has to be decided against one source. Answering from the precomputed cache while
/// falling through to a fresh state and mempool read derives two independent long poll IDs that
/// never match each other, so a client alternates between them, every call returns at once, and
/// the miner's work is cancelled each time.
#[tokio::test(flavor = "multi_thread")]
async fn getblocktemplate_long_poll_waits_for_a_new_template() {
    let _init_guard = zebra_test::init();

    let net = Network::Mainnet;

    let request_delay = Duration::from_secs(60);
    let mempool: MockService<_, _, _, BoxError> = MockService::build()
        .with_max_request_delay(request_delay)
        .for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let read_state: MockService<_, _, _, BoxError> = MockService::build()
        .with_max_request_delay(request_delay)
        .for_unit_tests();

    let mut mock_sync_status = MockSyncStatus::default();
    mock_sync_status.set_is_close_to_tip(true);

    let mining_conf = mining::Config {
        miner_address: Some(ZcashAddress::from_transparent_p2pkh(
            NetworkType::from(NetworkKind::from(&net)),
            [0x7e; 20],
        )),
        extra_coinbase_data: None,
        miner_memo: None,
        internal_miner: false,
    };

    let tip_height = NetworkUpgrade::Nu5
        .activation_height(&net)
        .expect("nu5 activation height");
    let tip_hash =
        Hash::from_hex("0000000000d723156d9b65ffcf4984da7a19675ed7e2f06d9e5d5188af087bf8").unwrap();

    let (mock_tip, mock_tip_sender) = MockChainTip::new();
    mock_tip_sender.send_best_tip_height(tip_height);
    mock_tip_sender.send_best_tip_hash(tip_hash);
    mock_tip_sender.send_best_tip_block_time(chrono::Utc::now());

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        net.clone(),
        mining_conf,
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        state.clone(),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        mock_sync_status,
        mock_tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // Counts the state tip reads: the long poll validates the cached template against the state
    // tip once per wake, so this separates a parked call from one spinning through its wait.
    let tip_reads = Arc::new(AtomicUsize::new(0));

    let chain_history_root = fake_history_tree(&net).hash();
    let now = DateTime32::now();
    let read_state_responder = tokio::spawn({
        let mut read_state = read_state.clone();
        let tip_reads = tip_reads.clone();
        async move {
            loop {
                let tip_reads = tip_reads.clone();
                read_state
                    .expect_request_that(|req| {
                        matches!(
                            req,
                            ReadRequest::ChainInfo
                                | ReadRequest::Tip
                                | ReadRequest::MiningCandidate
                                | ReadRequest::MiningCandidateChanges
                        )
                    })
                    .await
                    .respond_with(move |req| match req {
                        ReadRequest::ChainInfo => {
                            ReadResponse::ChainInfo(GetBlockTemplateChainInfo {
                                expected_difficulty: CompactDifficulty::from(
                                    ExpandedDifficulty::from(U256::one()),
                                ),
                                tip_height,
                                tip_hash,
                                cur_time: now,
                                min_time: now,
                                max_time: now.saturating_add(
                                    zebra_chain::serialization::Duration32::from_minutes(2),
                                ),
                                chain_history_root,
                                chain_value_pools: Default::default(),
                            })
                        }
                        ReadRequest::Tip => {
                            tip_reads.fetch_add(1, Ordering::SeqCst);
                            ReadResponse::Tip(Some((tip_height, tip_hash)))
                        }
                        ReadRequest::MiningCandidate => ReadResponse::MiningCandidate(None),
                        ReadRequest::MiningCandidateChanges => {
                            ReadResponse::MiningCandidateChanges(Default::default())
                        }
                        other => panic!("unexpected read state request: {other:?}"),
                    });
            }
        }
    });

    // A transaction the mempool only reports once the test asks it to.
    //
    // The precomputed template is built before that, so afterwards a fresh mempool read derives a
    // different long poll ID than the cached template's. That disagreement is what a fall-through
    // turns into an immediate answer, and it is the whole point of this test: with an empty
    // mempool both sources agree and nothing is exercised.
    let tx = Arc::new(Transaction::test_v1(
        vec![],
        vec![],
        transaction::LockTime::unlocked(),
    ));
    let unmined_tx = UnminedTx {
        transaction: tx.clone(),
        id: tx.unmined_id(),
        size: tx.zcash_serialized_size(),
        conventional_fee: 0.try_into().unwrap(),
    };
    let mempool_tx = VerifiedUnminedTx {
        conventional_actions: zip317::conventional_actions(&unmined_tx.transaction),
        transaction: unmined_tx,
        miner_fee: 0.try_into().unwrap(),
        legacy_sigop_count: 0,
        p2sh_sigop_count: 0,
        unpaid_actions: 0,
        fee_weight_ratio: 1.0,
        time: None,
        height: None,
        spent_outputs: Arc::new(vec![]),
    };

    let mempool_has_tx = Arc::new(AtomicBool::new(false));

    // A mempool that keeps answering, so a fall-through to the synchronous path would succeed and
    // return a competing template rather than blocking this test.
    let mempool_responder = tokio::spawn({
        let mut mempool = mempool.clone();
        let mempool_has_tx = mempool_has_tx.clone();
        async move {
            loop {
                let transactions = if mempool_has_tx.load(Ordering::SeqCst) {
                    vec![mempool_tx.clone()]
                } else {
                    vec![]
                };

                mempool
                    .expect_request(mempool::Request::FullTransactions)
                    .await
                    .respond(mempool::Response::FullTransactions {
                        transactions,
                        transaction_dependencies: Default::default(),
                        last_seen_tip_hash: tip_hash,
                    });
            }
        }
    });

    let updater = rpc
        .spawn_block_template_updater(&zebra_node_services::mempool::MempoolTxSubscriber::new(
            tokio::sync::broadcast::channel(1).0,
        ))
        .expect("mining is configured");

    let template_cache = rpc
        .gbt
        .template_cache()
        .expect("the miner params were not overridden")
        .clone();

    tokio::time::timeout(Duration::from_secs(30), async {
        let mut templates = template_cache.subscribe();
        while template_cache
            .template_for_tip(tip_hash, &net, DateTime32::now())
            .is_none()
        {
            templates.changed().await;
        }
    })
    .await
    .expect("the updater task should precompute a template for the chain tip");

    let template = rpc
        .get_block_template(None)
        .await
        .expect("getblocktemplate should succeed")
        .try_into_template()
        .expect("getblocktemplate without parameters should return a template");

    // From here a fresh mempool read disagrees with the cached template, while the cache keeps
    // serving the template the client already has.
    mempool_has_tx.store(true, Ordering::SeqCst);

    // Long polling on the template this client just received: the cache still holds it, so the
    // call has to wait. The chain tip is fixed and `max_time` is over a minute away, so returning
    // at all within this window means it answered from a second, disagreeing ID source.
    let long_poll = tokio::spawn({
        let rpc = rpc.clone();
        let long_poll_id = template.long_poll_id;
        async move {
            rpc.get_block_template(Some(GetBlockTemplateParameters {
                mode: GetBlockTemplateRequestMode::Template,
                data: None,
                capabilities: vec![],
                long_poll_id: Some(long_poll_id),
                _work_id: None,
            }))
            .await
        }
    });

    // A client alternating between two ID sources gets its answer in milliseconds, so these
    // windows only have to outlast that.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let tip_reads_settled = tip_reads.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(250)).await;

    assert!(
        !long_poll.is_finished(),
        "long polling on the current template must wait for a change, not return immediately",
    );

    // Parking and spinning both fail to return, so check the work too: each wake costs a state
    // tip read, and a parked call makes none, while a call spinning through its wait makes
    // thousands in this window.
    assert_eq!(
        tip_reads.load(Ordering::SeqCst),
        tip_reads_settled,
        "long polling should park after validating the tip, not spin through its wait",
    );

    long_poll.abort();

    read_state_responder.abort();
    mempool_responder.abort();
    updater.abort();
}

/// Expiry notifies a waiting miner once, but re-polling expired work waits for a real change.
#[tokio::test(start_paused = true)]
async fn getblocktemplate_long_poll_expires_once() {
    let _init_guard = zebra_test::init();

    for cached in [false, true] {
        let net = Network::Mainnet;
        let tip_height = NetworkUpgrade::Nu5.activation_height(&net).unwrap();
        let tip_hash = Hash([1; 32]);
        let now = DateTime32::from(1_700_000_000);
        let max_time = now.saturating_add(Duration32::from_seconds(10));
        let chain_info = GetBlockTemplateChainInfo {
            expected_difficulty: CompactDifficulty::from(ExpandedDifficulty::from(U256::one())),
            tip_height,
            tip_hash,
            cur_time: now,
            min_time: now,
            max_time,
            chain_history_root: fake_history_tree(&net).hash(),
            chain_value_pools: Default::default(),
        };
        let (chain_info_tx, chain_info_rx) = tokio::sync::watch::channel(chain_info.clone());
        let mempool_tip = chain_info_rx.clone();
        let state_reads = Arc::new(AtomicUsize::new(0));
        let read_state = tower::service_fn({
            let state_reads = state_reads.clone();
            move |request| {
                state_reads.fetch_add(1, Ordering::SeqCst);
                let chain_info = chain_info_rx.borrow().clone();
                async move {
                    Ok::<_, BoxError>(match request {
                        ReadRequest::Tip => {
                            ReadResponse::Tip(Some((chain_info.tip_height, chain_info.tip_hash)))
                        }
                        ReadRequest::ChainInfo => ReadResponse::ChainInfo(chain_info),
                        ReadRequest::MiningCandidate => ReadResponse::MiningCandidate(None),
                        ReadRequest::MiningCandidateChanges => {
                            ReadResponse::MiningCandidateChanges(Default::default())
                        }
                        other => panic!("unexpected state request: {other:?}"),
                    })
                }
            }
        });
        let mempool = tower::service_fn(move |request| {
            let tip_hash = mempool_tip.borrow().tip_hash;
            async move {
                assert!(matches!(request, mempool::Request::FullTransactions));
                Ok::<_, BoxError>(mempool::Response::FullTransactions {
                    transactions: vec![],
                    transaction_dependencies: Default::default(),
                    last_seen_tip_hash: tip_hash,
                })
            }
        });
        let (mock_tip, mock_tip_sender) = MockChainTip::new();
        mock_tip_sender.send_best_tip_height(tip_height);
        mock_tip_sender.send_best_tip_hash(tip_hash);
        mock_tip_sender.send_best_tip_block_time(chrono::Utc::now());
        let mut sync = MockSyncStatus::default();
        sync.set_is_close_to_tip(true);
        let (_tx, rx) = tokio::sync::watch::channel(None);
        let (mut rpc, queue) = RpcImpl::new(
            net.clone(),
            mining::Config {
                miner_address: Some(ZcashAddress::from_transparent_p2pkh(
                    NetworkType::Main,
                    [0x7e; 20],
                )),
                ..Default::default()
            },
            false,
            "0.0.1",
            "RPC test",
            mempool,
            MockService::build().for_unit_tests(),
            read_state,
            MockService::build().for_unit_tests(),
            sync,
            mock_tip,
            MockAddressBookPeers::default(),
            rx,
            None,
        );
        let clock = Arc::new(AtomicU32::new(now.timestamp()));
        rpc.template_clock = Some(clock.clone());
        let cache = rpc.gbt.template_cache().unwrap();
        let make_template = |chain_info: &GetBlockTemplateChainInfo| {
            BlockTemplateResponse::new_internal(
                &net,
                &rpc.gbt.coinbase_cache(),
                rpc.gbt.miner_params().unwrap(),
                chain_info,
                LongPollInput::new(
                    chain_info.tip_height,
                    chain_info.tip_hash,
                    chain_info.max_time,
                    std::iter::empty(),
                )
                .generate_id(),
                vec![],
                None,
            )
            .unwrap()
        };
        let template = make_template(&chain_info);
        if cached {
            cache.publish(template.clone());
        }
        let parameters = || {
            Some(GetBlockTemplateParameters {
                long_poll_id: Some(template.long_poll_id),
                ..Default::default()
            })
        };

        let waiting = rpc.get_block_template(parameters());
        tokio::pin!(waiting);
        assert!(
            futures::poll!(&mut waiting).is_pending(),
            "cached: {cached}"
        );

        // The original monotonic deadline has elapsed, but max_time itself is still valid.
        clock.store(max_time.timestamp(), Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(11)).await;
        assert!(
            futures::poll!(&mut waiting).is_pending(),
            "max_time is inclusive"
        );

        // A deadline wakeup after wall-clock rollback must not falsely report expiry.
        clock.store(now.timestamp(), Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(
            futures::poll!(&mut waiting).is_pending(),
            "clock rolled back"
        );

        // Jump past max_time before the newly armed deadline. A cache/mempool refresh must
        // notice expiry rather than disable the deadline and keep waiting indefinitely.
        clock.store(max_time.timestamp() + 1, Ordering::SeqCst);
        if cached {
            cache.publish(template.clone());
        } else {
            tokio::time::advance(Duration::from_secs(
                types::get_block_template::constants::MEMPOOL_LONG_POLL_INTERVAL,
            ))
            .await;
        }
        let expired = tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("a forward clock jump must end the long poll")
            .expect("expired work can be replaced")
            .try_into_template()
            .expect("template-mode response");
        assert_eq!(expired.long_poll_id, template.long_poll_id);
        assert_eq!(expired.submit_old, Some(false), "cached: {cached}");

        // The miner re-polls the same now-expired ID. It must park, not notify again or
        // wake every second. Normal mempool refreshes remain enabled on the on-demand path.
        let waiting = rpc.get_block_template(parameters());
        tokio::pin!(waiting);
        assert!(
            futures::poll!(&mut waiting).is_pending(),
            "cached: {cached}"
        );
        let reads_before_wait = state_reads.load(Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(
            futures::poll!(&mut waiting).is_pending(),
            "expired ID must wait"
        );
        assert_eq!(
            state_reads.load(Ordering::SeqCst),
            reads_before_wait,
            "already-expired work must not recheck every second, cached: {cached}",
        );
        if cached {
            cache.publish(template.clone());
        } else {
            tokio::time::advance(Duration::from_secs(
                types::get_block_template::constants::MEMPOOL_LONG_POLL_INTERVAL,
            ))
            .await;
        }
        assert!(
            futures::poll!(&mut waiting).is_pending(),
            "unchanged refresh must wait"
        );

        // A new block changes the ID and releases the miner normally.
        let mut replacement_info = chain_info;
        replacement_info.tip_height = tip_height.next().unwrap();
        replacement_info.tip_hash = Hash([2; 32]);
        replacement_info.max_time = max_time.saturating_add(Duration32::from_seconds(30));
        let replacement = make_template(&replacement_info);
        mock_tip_sender.send_best_tip_height(replacement_info.tip_height);
        mock_tip_sender.send_best_tip_hash(replacement_info.tip_hash);
        chain_info_tx.send_replace(replacement_info);
        if cached {
            cache.publish(replacement.clone());
        }
        let response = tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("changed work must end the long poll")
            .expect("replacement template is valid")
            .try_into_template()
            .expect("template-mode response");
        assert_eq!(response.long_poll_id, replacement.long_poll_id);
        assert_eq!(response.submit_old, Some(false));
        queue.abort();
    }
}

/// Checks that `getblocktemplate` doesn't serve a precomputed template for a block the state has
/// already committed, even while the chain tip channel still names that block's parent.
///
/// The state's write task publishes a committed block to the read state before it updates the chain
/// tip channel (`update_latest_chain_channels()`), so there is an interval where `ReadRequest::Tip`
/// and `ReadRequest::ChainInfo` report the new tip and `latest_chain_tip` still reports the old one.
/// A precomputed template for the old tip is stale work in that interval: the node has extended the
/// chain itself, and every share a miner computes on it is wasted.
///
/// The interval is microseconds wide in production, so this test holds it open instead: the mock
/// chain tip never advances past the first tip, while the state reports the second one.
#[tokio::test(flavor = "multi_thread")]
async fn getblocktemplate_ignores_precomputed_template_when_tip_channel_lags_state() {
    let _init_guard = zebra_test::init();

    let net = Network::Mainnet;

    let request_delay = Duration::from_secs(30);
    let mempool: MockService<_, _, _, BoxError> = MockService::build()
        .with_max_request_delay(request_delay)
        .for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let read_state: MockService<_, _, _, BoxError> = MockService::build()
        .with_max_request_delay(request_delay)
        .for_unit_tests();

    let mut mock_sync_status = MockSyncStatus::default();
    mock_sync_status.set_is_close_to_tip(true);

    let mining_conf = mining::Config {
        miner_address: Some(ZcashAddress::from_transparent_p2pkh(
            NetworkType::from(NetworkKind::from(&net)),
            [0x7e; 20],
        )),
        extra_coinbase_data: None,
        miner_memo: None,
        internal_miner: false,
    };

    let tip_height = NetworkUpgrade::Nu5
        .activation_height(&net)
        .expect("nu5 activation height");
    let tip_hash =
        Hash::from_hex("0000000000d723156d9b65ffcf4984da7a19675ed7e2f06d9e5d5188af087bf8").unwrap();

    // The block the state commits while the chain tip channel still reports its parent.
    let committed_height = tip_height.next().expect("height is below Height::MAX");
    let committed_hash =
        Hash::from_hex("0000000000b6a5024aa412120b684a509ba8fd57e01de07bc2a84e4d3719a9f1").unwrap();

    let (mock_tip, mock_tip_sender) = MockChainTip::new();
    mock_tip_sender.send_best_tip_height(tip_height);
    mock_tip_sender.send_best_tip_hash(tip_hash);
    mock_tip_sender.send_best_tip_block_time(chrono::Utc::now());

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        net.clone(),
        mining_conf,
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        state.clone(),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        mock_sync_status,
        mock_tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    let spawn_responders = |tip_height: Height, tip_hash: Hash| {
        let mut read_state = read_state.clone();
        let mut mempool = mempool.clone();
        let chain_history_root = fake_history_tree(&net).hash();

        let read_state_responder = tokio::spawn(async move {
            loop {
                read_state
                    .expect_request_that(|_| true)
                    .await
                    .respond_with(move |req| match req {
                        ReadRequest::ChainInfo => {
                            ReadResponse::ChainInfo(GetBlockTemplateChainInfo {
                                expected_difficulty: CompactDifficulty::from(
                                    ExpandedDifficulty::from(U256::one()),
                                ),
                                tip_height,
                                tip_hash,
                                cur_time: DateTime32::from(1654008617),
                                min_time: DateTime32::from(1654008606),
                                max_time: DateTime32::from(1654008728),
                                chain_history_root,
                                chain_value_pools: Default::default(),
                            })
                        }
                        ReadRequest::Tip => ReadResponse::Tip(Some((tip_height, tip_hash))),
                        ReadRequest::MiningCandidate => ReadResponse::MiningCandidate(None),
                        ReadRequest::MiningCandidateChanges => {
                            ReadResponse::MiningCandidateChanges(Default::default())
                        }
                        other => panic!("unexpected read state request: {other:?}"),
                    });
            }
        });

        let mempool_responder = tokio::spawn(async move {
            loop {
                mempool
                    .expect_request(mempool::Request::FullTransactions)
                    .await
                    .respond(mempool::Response::FullTransactions {
                        transactions: vec![],
                        transaction_dependencies: Default::default(),
                        last_seen_tip_hash: tip_hash,
                    });
            }
        });

        (read_state_responder, mempool_responder)
    };

    // Fill the cache with a template for the tip both the state and the channel agree on.
    let (read_state_responder, mempool_responder) = spawn_responders(tip_height, tip_hash);

    let updater = rpc
        .spawn_block_template_updater(&zebra_node_services::mempool::MempoolTxSubscriber::new(
            tokio::sync::broadcast::channel(1).0,
        ))
        .expect("mining is configured");

    let template_cache = rpc
        .gbt
        .template_cache()
        .expect("the miner params were not overridden")
        .clone();

    tokio::time::timeout(Duration::from_secs(30), async {
        let mut templates = template_cache.subscribe();
        while template_cache
            .template_for_tip(tip_hash, &net, DateTime32::now())
            .is_none()
        {
            templates.changed().await;
        }
    })
    .await
    .expect("the updater task should precompute a template for the chain tip");

    // Commit a block in the state without advancing the chain tip channel.
    read_state_responder.abort();
    mempool_responder.abort();
    let (read_state_responder, mempool_responder) =
        spawn_responders(committed_height, committed_hash);

    let template = tokio::time::timeout(Duration::from_secs(30), rpc.get_block_template(None))
        .await
        .expect("getblocktemplate should answer while the chain tip channel lags the state")
        .expect("getblocktemplate should succeed")
        .try_into_template()
        .expect("getblocktemplate without parameters should return a template");

    assert_eq!(
        template.previous_block_hash, committed_hash,
        "getblocktemplate must build on the block the state committed, not on the tip the chain \
         tip channel still reports",
    );
    assert_eq!(template.height, committed_height.0 + 1);

    read_state_responder.abort();
    mempool_responder.abort();
    updater.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_submitblock_errors() {
    let _init_guard = zebra_test::init();

    // Create a continuous chain of mainnet blocks from genesis
    let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
        .values()
        .map(|block_bytes| block_bytes.zcash_deserialize_into().unwrap())
        .collect();

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    // Create a populated state service
    let (state, read_state, tip, _) = zebra_state::populated_state(blocks, &Mainnet).await;

    // Init RPCs
    let (block_verifier_router, _, _, _) = zebra_consensus::router::init_test(
        zebra_consensus::Config::default(),
        &Mainnet,
        state.clone(),
    )
    .await;

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        state.clone(),
        Buffer::new(read_state.clone(), 1),
        block_verifier_router,
        MockSyncStatus::default(),
        tip.clone(),
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // Try to submit pre-populated blocks and assert that it responds with duplicate.
    for &block_bytes in zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS.values() {
        let submit_block_response = rpc.submit_block(HexData(block_bytes.into()), None).await;

        assert_eq!(
            submit_block_response,
            Ok(SubmitBlockErrorResponse::Duplicate.into())
        );
    }

    let submit_block_response = rpc
        .submit_block(
            HexData(zebra_test::vectors::BAD_BLOCK_MAINNET_202_BYTES.to_vec()),
            None,
        )
        .await;

    assert_eq!(
        submit_block_response,
        Ok(SubmitBlockErrorResponse::Rejected.into())
    );

    mempool.expect_no_requests().await;

    // See zebrad's `integration::regtest::regtest_block_templates_are_valid_block_submissions`
    // for the success case.
}

/// `submitblock` stops waiting for a block that the block verifier doesn't answer for, like a
/// block whose parent is still being verified, and reports that the block wasn't validated. The
/// block's verification carries on, and the block is announced when it is committed.
#[tokio::test(start_paused = true)]
async fn rpc_submitblock_stops_waiting_for_the_block_verifier() {
    use crate::SubmitBlockChannel;

    let _init_guard = zebra_test::init();

    let mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut block_verifier_router: MockService<_, _, _, BoxError> =
        MockService::build().for_unit_tests();

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let submitted_blocks = SubmitBlockChannel::new();
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool, 1),
        Buffer::new(state, 1),
        Buffer::new(read_state, 1),
        block_verifier_router.clone(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        Some(submitted_blocks.sender()),
    );
    let mut mined_blocks = submitted_blocks.receiver();

    let block_bytes = zebra_test::vectors::BLOCK_MAINNET_1_BYTES.to_vec();
    let block: Block = block_bytes
        .zcash_deserialize_into()
        .expect("the test vector is a valid block");
    let mut submission =
        tokio::spawn(async move { rpc.submit_block(HexData(block_bytes), None).await });

    // Keep the request without answering it, as the verifier does for a block that waits for
    // its parent.
    let pending_request = block_verifier_router
        .expect_request_that(|request| matches!(request, zebra_consensus::Request::Commit(_)))
        .await;

    let just_before = SUBMIT_BLOCK_TIMEOUT - Duration::from_secs(1);
    assert!(
        tokio::time::timeout(just_before, &mut submission)
            .await
            .is_err(),
        "submitblock waits for the block verifier until its timeout",
    );

    let response = tokio::time::timeout(Duration::from_secs(2), submission)
        .await
        .expect("submitblock answers at its timeout")
        .expect("the submitblock task doesn't panic");
    assert_eq!(response, Ok(SubmitBlockErrorResponse::Inconclusive.into()));
    assert!(
        mined_blocks.try_recv().is_err(),
        "a block isn't announced before it is committed",
    );

    // The request wasn't dropped: the block is committed after the answer, and announced.
    pending_request.respond(block.hash());
    let mined_block = tokio::time::timeout(Duration::from_secs(1), mined_blocks.recv())
        .await
        .expect("the block is announced once it is committed");
    assert_eq!(mined_block, Some((block.hash(), Height(1))));
}

/// `submitblock` gives the block verifier a solved block proposal with the proposal's decoded
/// transactions, and decodes any other block.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_submitblock_reuses_validated_proposal_transactions() {
    use crate::{methods::types::get_block_template::BlockProposalResponse, SubmitBlockChannel};

    let _init_guard = zebra_test::init();

    // The verifier accepts every block, and reports the blocks it gets.
    let (verified_tx, mut verified_rx) = tokio::sync::mpsc::unbounded_channel();
    let verifier = tower::service_fn(move |request: zebra_consensus::Request| {
        let block = request.block();
        let hash = block.hash();
        verified_tx
            .send(block)
            .expect("the test holds the receiver");
        std::future::ready(Ok::<_, BoxError>(hash))
    });

    let proposal_bytes = zebra_test::vectors::BLOCK_MAINNET_1687107_BYTES.to_vec();
    let proposal: Arc<Block> = proposal_bytes
        .zcash_deserialize_into()
        .expect("the test vector is a valid block");
    let tip_height = Height(1_687_106);

    // The proposal check reads the chain info, to check that the proposal extends the tip.
    let chain_info = GetBlockTemplateChainInfo {
        tip_height,
        tip_hash: proposal.header.previous_block_hash,
        chain_value_pools: ValueBalance::zero(),
        expected_difficulty: proposal.header.difficulty_threshold,
        cur_time: DateTime32::now(),
        min_time: DateTime32::now(),
        max_time: DateTime32::now(),
        chain_history_root: fake_history_tree(&Mainnet).hash(),
    };
    let read_state = tower::service_fn(move |request| {
        assert!(matches!(request, ReadRequest::ChainInfo));
        std::future::ready(Ok::<_, BoxError>(ReadResponse::ChainInfo(
            chain_info.clone(),
        )))
    });

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (mock_tip, tip_sender) = MockChainTip::new();
    tip_sender.send_best_tip_height(tip_height);
    tip_sender.send_best_tip_block_time(chrono::Utc::now());
    let mut sync_status = MockSyncStatus::default();
    sync_status.set_is_close_to_tip(true);
    let submitted_blocks = SubmitBlockChannel::new();
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        MockService::build().for_unit_tests::<mempool::Request, mempool::Response, BoxError>(),
        MockService::build()
            .for_unit_tests::<zebra_state::Request, zebra_state::Response, BoxError>(),
        read_state,
        verifier,
        sync_status,
        mock_tip,
        MockAddressBookPeers::default(),
        rx,
        Some(submitted_blocks.sender()),
    );

    let response = rpc
        .get_block_template(Some(GetBlockTemplateParameters {
            mode: GetBlockTemplateRequestMode::Proposal,
            data: Some(HexData(proposal_bytes.clone())),
            ..Default::default()
        }))
        .await
        .expect("the proposal is checked");
    assert_eq!(
        response,
        GetBlockTemplateResponse::ProposalMode(BlockProposalResponse::Valid),
    );
    let proposal = verified_rx.recv().await.expect("the proposal was verified");
    assert!(proposal.transactions.len() > 1);

    // A refreshed block template with the same transactions only has a new time, which follows
    // the version and three 32-byte fields in the header. Its proposal has the first proposal's
    // transaction objects, so the block verifier finds a solved block's transactions in either
    // proposal by comparing pointers.
    let mut refreshed_bytes = proposal_bytes.clone();
    refreshed_bytes[4 + 32 + 32 + 32] ^= 1;

    let response = rpc
        .get_block_template(Some(GetBlockTemplateParameters {
            mode: GetBlockTemplateRequestMode::Proposal,
            data: Some(HexData(refreshed_bytes.clone())),
            ..Default::default()
        }))
        .await
        .expect("the refreshed proposal is checked");
    assert_eq!(
        response,
        GetBlockTemplateResponse::ProposalMode(BlockProposalResponse::Valid),
    );
    let refreshed = verified_rx
        .recv()
        .await
        .expect("the refreshed proposal was verified");
    assert_ne!(refreshed.header.time, proposal.header.time);
    assert!(
        refreshed
            .transactions
            .iter()
            .zip(&proposal.transactions)
            .all(|(refreshed, proposal)| Arc::ptr_eq(refreshed, proposal)),
        "a proposal with a validated proposal's transactions isn't decoded again",
    );

    // Solving a proposal only changes the nonce and solution in its header. The nonce follows
    // the time and the difficulty threshold.
    let mut solved_bytes = refreshed_bytes.clone();
    solved_bytes[4 + 32 + 32 + 32 + 4 + 4] ^= 1;

    let response = rpc.submit_block(HexData(solved_bytes), None).await;
    assert_eq!(response, Ok(SubmitBlockResponse::Accepted));
    let solved = verified_rx.recv().await.expect("the block was verified");
    assert_ne!(solved.hash(), refreshed.hash());
    assert_eq!(solved.header.time, refreshed.header.time);
    assert!(
        solved
            .transactions
            .iter()
            .zip(&refreshed.transactions)
            .all(|(solved, refreshed)| Arc::ptr_eq(solved, refreshed)),
        "a solved proposal's transactions aren't decoded again",
    );

    // A block that wasn't validated as a proposal is decoded.
    let other_bytes = zebra_test::vectors::BLOCK_MAINNET_1687106_BYTES.to_vec();
    let other: Arc<Block> = other_bytes
        .zcash_deserialize_into()
        .expect("the test vector is a valid block");

    let response = rpc.submit_block(HexData(other_bytes), None).await;
    assert_eq!(response, Ok(SubmitBlockResponse::Accepted));
    let submitted = verified_rx.recv().await.expect("the block was verified");
    assert_eq!(submitted, other);
}

/// The bytes after a block proposal aren't kept with its transactions. So proposals that only
/// differ in those bytes are kept once, and don't take the places of other proposals.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_proposal_transactions_are_kept_without_trailing_bytes() {
    use crate::methods::types::get_block_template::{
        proposal::MAX_PROPOSAL_TRANSACTIONS, BlockProposalResponse,
    };

    let _init_guard = zebra_test::init();

    // The verifier accepts every block.
    let verifier = tower::service_fn(|request: zebra_consensus::Request| {
        std::future::ready(Ok::<_, BoxError>(request.block().hash()))
    });

    let proposal_bytes = zebra_test::vectors::BLOCK_MAINNET_1687107_BYTES.to_vec();
    let proposal: Arc<Block> = proposal_bytes
        .zcash_deserialize_into()
        .expect("the test vector is a valid block");
    let tip_height = Height(1_687_106);

    // The proposal check reads the chain info, to check that the proposal extends the tip.
    let chain_info = GetBlockTemplateChainInfo {
        tip_height,
        tip_hash: proposal.header.previous_block_hash,
        chain_value_pools: ValueBalance::zero(),
        expected_difficulty: proposal.header.difficulty_threshold,
        cur_time: DateTime32::now(),
        min_time: DateTime32::now(),
        max_time: DateTime32::now(),
        chain_history_root: fake_history_tree(&Mainnet).hash(),
    };
    let read_state = tower::service_fn(move |request| {
        assert!(matches!(request, ReadRequest::ChainInfo));
        std::future::ready(Ok::<_, BoxError>(ReadResponse::ChainInfo(
            chain_info.clone(),
        )))
    });

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (mock_tip, tip_sender) = MockChainTip::new();
    tip_sender.send_best_tip_height(tip_height);
    tip_sender.send_best_tip_block_time(chrono::Utc::now());
    let mut sync_status = MockSyncStatus::default();
    sync_status.set_is_close_to_tip(true);
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        MockService::build().for_unit_tests::<mempool::Request, mempool::Response, BoxError>(),
        MockService::build()
            .for_unit_tests::<zebra_state::Request, zebra_state::Response, BoxError>(),
        read_state,
        verifier,
        sync_status,
        mock_tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    let check_proposal = |bytes: Vec<u8>| async {
        let response = rpc
            .get_block_template(Some(GetBlockTemplateParameters {
                mode: GetBlockTemplateRequestMode::Proposal,
                data: Some(HexData(bytes)),
                ..Default::default()
            }))
            .await
            .expect("the proposal is checked");
        assert_eq!(
            response,
            GetBlockTemplateResponse::ProposalMode(BlockProposalResponse::Valid),
        );
    };
    let is_kept = |bytes: &[u8]| {
        rpc.gbt
            .proposal_transactions()
            .block_with_validated_transactions(bytes)
            .is_some()
    };

    // Another proposal's transactions are kept first, so they are the first to be dropped.
    let mut other_bytes = zebra_test::vectors::BLOCK_MAINNET_1687106_BYTES.to_vec();
    let other: Arc<Block> = other_bytes
        .zcash_deserialize_into()
        .expect("the test vector is a valid block");
    rpc.gbt.proposal_transactions().insert(other, &other_bytes);
    assert!(is_kept(&other_bytes));

    // More proposals than are kept, which only differ in the bytes after the block.
    for trailing_byte in 0..=MAX_PROPOSAL_TRANSACTIONS {
        let mut bytes = proposal_bytes.clone();
        bytes.push(u8::try_from(trailing_byte).expect("the number of kept proposals is small"));
        check_proposal(bytes).await;
    }

    assert!(
        is_kept(&proposal_bytes),
        "the proposal is found by the block's own bytes"
    );
    assert!(
        is_kept(&other_bytes),
        "bytes after a proposal don't give it another place"
    );

    // The same bytes after another block aren't that block's proposal.
    other_bytes.push(0);
    assert!(!is_kept(&other_bytes));
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_validateaddress() {
    let _init_guard = zebra_test::init();

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // t1 address: valid
    let validate_address = rpc
        .validate_address("t1fMAAnYrpwt1HQ8ZqxeFqVSSi6PQjwTLUm".to_string())
        .await
        .expect("we should have a validate_address::Response");

    assert!(
        validate_address.is_valid,
        "t1 address should be valid on Mainnet"
    );

    // t3 address: valid
    let validate_address = rpc
        .validate_address("t3fqvkzrrNaMcamkQMwAyHRjfDdM2xQvDTR".to_string())
        .await
        .expect("we should have a validate_address::Response");

    assert!(
        validate_address.is_valid,
        "Mainnet founder address should be valid on Mainnet"
    );

    // t2 address: invalid
    let validate_address = rpc
        .validate_address("t2UNzUUx8mWBCRYPRezvA363EYXyEpHokyi".to_string())
        .await
        .expect("We should have a validate_address::Response");

    assert_eq!(
        validate_address,
        ValidateAddressResponse::invalid(),
        "Testnet founder address should be invalid on Mainnet"
    );

    // tex address: valid
    let validate_address = rpc
        .validate_address("tex1s2rt77ggv6q989lr49rkgzmh5slsksa9khdgte".to_string())
        .await
        .expect("we should have a validate_address::Response");

    assert!(
        validate_address.is_valid,
        "ZIP-230 sample address should be valid on Mainnet"
    );

    // sprout address: invalid
    let validate_address = rpc
        .validate_address(
            "zs1z7rejlpsa98s2rrrfkwmaxu53e4ue0ulcrw0h4x5g8jl04tak0d3mm47vdtahatqrlkngh9slya"
                .to_string(),
        )
        .await
        .expect("We should have a validate_address::Response");

    assert_eq!(
        validate_address,
        ValidateAddressResponse::invalid(),
        "Sapling address should be invalid on Mainnet"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_validateaddress_regtest() {
    let _init_guard = zebra_test::init();

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Testnet(Arc::new(
            Parameters::new_regtest(Default::default())
                .expect("failed to build regtest parameters"),
        )),
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // t1 address: invalid
    let validate_address = rpc
        .validate_address("t1fMAAnYrpwt1HQ8ZqxeFqVSSi6PQjwTLUm".to_string())
        .await
        .expect("we should have a validate_address::Response");

    assert_eq!(
        validate_address,
        ValidateAddressResponse::invalid(),
        "t1 address should be invalid on Regtest"
    );

    // t3 address: invalid
    let validate_address = rpc
        .validate_address("t3fqvkzrrNaMcamkQMwAyHRjfDdM2xQvDTR".to_string())
        .await
        .expect("we should have a validate_address::Response");

    assert_eq!(
        validate_address,
        ValidateAddressResponse::invalid(),
        "Mainnet founder address should be invalid on Regtest"
    );

    // t2 address: valid
    let validate_address = rpc
        .validate_address("t2UNzUUx8mWBCRYPRezvA363EYXyEpHokyi".to_string())
        .await
        .expect("We should have a validate_address::Response");

    assert!(
        validate_address.is_valid,
        "t2 address should be valid on Regtest"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_z_validateaddress() {
    let _init_guard = zebra_test::init();

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // t1 address: valid
    let z_validate_address = rpc
        .z_validate_address("t1fMAAnYrpwt1HQ8ZqxeFqVSSi6PQjwTLUm".to_string())
        .await
        .expect("we should have a validate_address::Response");

    assert!(
        z_validate_address.is_valid,
        "t1 address should be valid on Mainnet"
    );

    // t3 address: valid
    let z_validate_address = rpc
        .z_validate_address("t3fqvkzrrNaMcamkQMwAyHRjfDdM2xQvDTR".to_string())
        .await
        .expect("we should have a z_validate_address::Response");

    assert!(
        z_validate_address.is_valid,
        "Mainnet founder address should be valid on Mainnet"
    );

    // t2 address: invalid
    let z_validate_address = rpc
        .z_validate_address("t2UNzUUx8mWBCRYPRezvA363EYXyEpHokyi".to_string())
        .await
        .expect("We should have a z_validate_address::Response");

    assert_eq!(
        z_validate_address,
        ZValidateAddressResponse::invalid(),
        "Testnet founder address should be invalid on Mainnet"
    );

    // tex address: valid
    let z_validate_address = rpc
        .z_validate_address("tex1s2rt77ggv6q989lr49rkgzmh5slsksa9khdgte".to_string())
        .await
        .expect("we should have a z_validate_address::Response");

    assert!(
        z_validate_address.is_valid,
        "ZIP-230 sample address should be valid on Mainnet"
    );

    // sprout address: invalid
    let z_validate_address = rpc
        .z_validate_address("zcWsmqT4X2V4jgxbgiCzyrAfRT1vi1F4sn7M5Pkh66izzw8Uk7LBGAH3DtcSMJeUb2pi3W4SQF8LMKkU2cUuVP68yAGcomL".to_string())
        .await
        .expect("We should have a validate_address::Response");

    assert_eq!(
        z_validate_address,
        ZValidateAddressResponse::invalid(),
        "Sprout address should be invalid on Mainnet"
    );

    // sapling address: valid
    let z_validate_address = rpc
        .z_validate_address(
            "zs1z7rejlpsa98s2rrrfkwmaxu53e4ue0ulcrw0h4x5g8jl04tak0d3mm47vdtahatqrlkngh9slya"
                .to_string(),
        )
        .await
        .expect("We should have a validate_address::Response");

    assert!(
        z_validate_address.is_valid,
        "Sapling address should be valid on Mainnet"
    );

    // unified address: valid
    let z_validate_address = rpc
        .z_validate_address("u1c4ndwzy9hx70zjdtq4qt4x3c7zm0fnh85g9thsc8sunjcpk905w898pdvw82gdpj2p0mggs9tm23u6mzwk3xn4q25fq4czglssz5l6rlj268wfamxn7z4pvmgxwfl55xf0ua2u03afw66579fplkh8mvx2tp6t8er3zvvvtvf8e43mjv7n32st3zpvamfpvmxdrnzesakax8jrq3l3e".to_string())
        .await
        .expect("We should have a validate_address::Response");

    assert!(
        z_validate_address.is_valid,
        "Unified address should be valid on Mainnet"
    );

    // ZIP 273 Unified Addresses with a post-quantum (PQ) receiver, beside an Orchard receiver
    // and alone: valid
    for address in [
        "tu1kjsmnuw0fw36t0ngxqv8jnskcp6dqk3tgc8ky9ss3zgztxk36m3auxcm9ttuddqjjeg7p5mwst8az8seq8p40d50j308t7vf8aqlpnky4phf7hf4wjzyadty3f3pjmylzrsqgmazasf5pf29qvfu3vc0qcklt8se",
        "tu1hnmn9q9pe082wu2r7d68ku52rgt5z72w9nqk0fh66xslchlzmurtegc9pta7k3h3shyncqeh04qs563e9vx077ay",
    ] {
        let z_validate_address = rpc
            .z_validate_address(address.to_string())
            .await
            .expect("We should have a validate_address::Response");

        assert!(z_validate_address.is_valid, "{address}");
        assert_eq!(
            z_validate_address.address_type,
            Some(crate::client::ZValidateAddressType::Unified),
            "{address}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_z_converttex() {
    use crate::server::error::LegacyCode;

    let _init_guard = zebra_test::init();

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // ZIP 320 reference test vector: <https://zips.z.cash/zip-0320#reference-implementation>
    const P2PKH: &str = "t1VmmGiyjVNeCjxDZzg7vZmd99WyzVby9yC";
    const TEX: &str = "tex1s2rt77ggv6q989lr49rkgzmh5slsksa9khdgte";

    let tex = rpc
        .z_convert_tex(P2PKH.to_string())
        .await
        .expect("a mainnet P2PKH address should convert");
    assert_eq!(tex, TEX, "conversion should match the ZIP 320 test vector");

    // Round trip: the TEX address is valid, and carries the same 20-byte hash as its source.
    assert!(
        rpc.validate_address(tex.clone())
            .await
            .expect("we should have a validate_address::Response")
            .is_valid,
        "converted TEX address should pass validateaddress"
    );
    let source: zebra_chain::transparent::Address = P2PKH.parse().expect("valid P2PKH");
    let converted: zebra_chain::transparent::Address = tex.parse().expect("valid TEX");
    assert_eq!(
        source.hash_bytes(),
        converted.hash_bytes(),
        "TEX address should re-encode the P2PKH validating key hash unchanged"
    );

    // Addresses that decode but aren't transparent P2PKH: zcashd returns -8.
    for (address, kind) in [
        ("t3fqvkzrrNaMcamkQMwAyHRjfDdM2xQvDTR", "P2SH"),
        (
            "zs1z7rejlpsa98s2rrrfkwmaxu53e4ue0ulcrw0h4x5g8jl04tak0d3mm47vdtahatqrlkngh9slya",
            "Sapling",
        ),
        (
            "u1c4ndwzy9hx70zjdtq4qt4x3c7zm0fnh85g9thsc8sunjcpk905w898pdvw82gdpj2p0mggs9tm23u6mzwk3xn4q25fq4czglssz5l6rlj268wfamxn7z4pvmgxwfl55xf0ua2u03afw66579fplkh8mvx2tp6t8er3zvvvtvf8e43mjv7n32st3zpvamfpvmxdrnzesakax8jrq3l3e",
            "unified",
        ),
        // zcashd can't decode TEX addresses at all and returns -5 here; Zebra can, so it
        // falls through to the "not P2PKH" check instead. The call is rejected either way.
        (TEX, "TEX"),
    ] {
        let error = rpc
            .z_convert_tex(address.to_string())
            .await
            .expect_err("non-P2PKH addresses must be rejected");
        assert_eq!(
            error.code(),
            i32::from(LegacyCode::InvalidParameter),
            "{kind} address should be rejected as an invalid parameter"
        );
        assert_eq!(error.message(), "Address is not a transparent p2pkh address");
    }

    // Addresses that don't decode, or are for another network: zcashd returns -5.
    for (address, kind) in [
        ("not an address", "garbage"),
        ("tmVqEASZxBNKFTbmASZikGa5fPLkd68iJyx", "Testnet P2PKH"),
    ] {
        let error = rpc
            .z_convert_tex(address.to_string())
            .await
            .expect_err("undecodable or wrong-network addresses must be rejected");
        assert_eq!(
            error.code(),
            i32::from(LegacyCode::InvalidAddressOrKey),
            "{kind} should be rejected as an invalid address on Mainnet"
        );
        assert_eq!(error.message(), "Invalid address");
    }
}

/// Addresses produced by `z_converttex` must be rejected by the address-index RPCs, rather
/// than silently returning an empty result. See the comment in `ValidateAddresses`.
#[test]
fn tex_addresses_are_rejected_by_the_address_index() {
    use crate::{methods::ValidateAddresses, server::error::LegacyCode};

    let _init_guard = zebra_test::init();

    const P2PKH: &str = "t1VmmGiyjVNeCjxDZzg7vZmd99WyzVby9yC";
    const TEX: &str = "tex1s2rt77ggv6q989lr49rkgzmh5slsksa9khdgte";

    // The underlying P2PKH address is still accepted, including alongside other addresses.
    GetAddressBalanceRequest::new(vec![P2PKH.to_string()])
        .valid_addresses(NetworkKind::Mainnet)
        .expect("a P2PKH address should be accepted");

    for addresses in [
        vec![TEX.to_string()],
        // A TEX address must not slip through by being mixed in with valid ones.
        vec![P2PKH.to_string(), TEX.to_string()],
    ] {
        let error = GetAddressBalanceRequest::new(addresses.clone())
            .valid_addresses(NetworkKind::Mainnet)
            .expect_err("a TEX address must be rejected");

        assert_eq!(
            error.code(),
            i32::from(LegacyCode::InvalidAddressOrKey),
            "TEX address in {addresses:?} should be rejected as an invalid address"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_z_converttex_regtest() {
    use crate::server::error::LegacyCode;

    let _init_guard = zebra_test::init();

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Testnet(Arc::new(
            Parameters::new_regtest(Default::default())
                .expect("failed to build regtest parameters"),
        )),
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // tm address (P2PKH): Testnet and Regtest share transparent address prefixes, so the input
    // decodes as Testnet, but the TEX HRP must be the Regtest one.
    let tex = rpc
        .z_convert_tex("tmVqEASZxBNKFTbmASZikGa5fPLkd68iJyx".to_string())
        .await
        .expect("a tm address should convert on Regtest");
    assert_eq!(tex, "texregtest1mjhhrt3ldpw98t2rxd9uzq9c25wer5nrttd29l");

    // The result round trips: Zebra parses the `texregtest` HRP back to a Regtest TEX address.
    assert!(
        rpc.validate_address(tex)
            .await
            .expect("we should have a validate_address::Response")
            .is_valid,
        "converted TEX address should pass validateaddress on Regtest"
    );

    // t1 address: wrong network
    let error = rpc
        .z_convert_tex("t1VmmGiyjVNeCjxDZzg7vZmd99WyzVby9yC".to_string())
        .await
        .expect_err("a Mainnet address must be rejected on Regtest");
    assert_eq!(error.code(), i32::from(LegacyCode::InvalidAddressOrKey));
    assert_eq!(error.message(), "Invalid address");
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_z_validateaddress_regtest() {
    let _init_guard = zebra_test::init();

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Testnet(Arc::new(
            Parameters::new_regtest(Default::default())
                .expect("failed to build regtest parameters"),
        )),
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // tm address (P2PKH): valid
    let z_validate_address = rpc
        .z_validate_address("tmVqEASZxBNKFTbmASZikGa5fPLkd68iJyx".to_string())
        .await
        .expect("we should have a validate_address::Response");

    assert!(
        z_validate_address.is_valid,
        "tm address (P2PKH) should be valid on Regtest"
    );

    // t2 address (P2SH): valid
    let z_validate_address = rpc
        .z_validate_address("t2MjoXQ2iDrjG9QXNZNCY9io8ecN4FJYK1u".to_string())
        .await
        .expect("we should have a z_validate_address::Response");

    assert!(
        z_validate_address.is_valid(),
        "t2 address (P2SH) should be valid on Regtest"
    );

    // sapling address: valid
    let z_validate_address = rpc
        .z_validate_address(
            "zregtestsapling1jalqhycwumq3unfxlzyzcktq3n478n82k2wacvl8gwfxk6ahshkxmtp2034qj28n7gl92ka5wca"
                .to_string(),
        )
        .await
        .expect("We should have a validate_address::Response");

    assert!(
        z_validate_address.is_valid,
        "Sapling address should be valid on Regtest"
    );

    // unified address: valid
    let z_validate_address = rpc
        .z_validate_address("uregtest1njwg60x0jarhyuuxrcdvw854p68cgdfe85822lmclc7z9vy9xqr7t49n3d97k2dwlee82skwwe0ens0rc06p4vr04tvd3j9ckl3qry83ckay4l4ngdq9atg7vuj9z58tfjs0mnsgyrnprtqfv8almu564z498zy6tp2aa569tk8fyhdazyhytel2m32awe4kuy6qq996um3ljaajj36".to_string())
        .await
        .expect("We should have a validate_address::Response");

    assert!(
        z_validate_address.is_valid,
        "Unified address should be valid on Regtest"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_getdifficulty() {
    let _init_guard = zebra_test::init();

    let read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    let mut mock_sync_status = MockSyncStatus::default();
    mock_sync_status.set_is_close_to_tip(true);

    #[allow(clippy::unnecessary_struct_initialization)]
    let mining_conf = mining::Config {
        miner_address: None,
        extra_coinbase_data: None,
        miner_memo: None,
        internal_miner: true,
    };

    // nu5 block height
    let fake_tip_height = NetworkUpgrade::Nu5.activation_height(&Mainnet).unwrap();
    // nu5 block hash
    let fake_tip_hash =
        Hash::from_hex("0000000000d723156d9b65ffcf4984da7a19675ed7e2f06d9e5d5188af087bf8").unwrap();
    //  nu5 block time + 1
    let fake_min_time = DateTime32::from(1654008606);
    // nu5 block time + 12
    let fake_cur_time = DateTime32::from(1654008617);
    // nu5 block time + 123
    let fake_max_time = DateTime32::from(1654008728);

    let (mock_tip, mock_tip_sender) = MockChainTip::new();
    mock_tip_sender.send_best_tip_height(fake_tip_height);
    mock_tip_sender.send_best_tip_hash(fake_tip_hash);
    mock_tip_sender.send_best_tip_block_time(chrono::Utc::now());

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        mining_conf,
        Default::default(),
        "0.0.1",
        "RPC test",
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        mock_sync_status,
        mock_tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // Fake the ChainInfo response: smallest numeric difficulty
    // (this is invalid on mainnet and testnet under the consensus rules)
    let fake_difficulty = CompactDifficulty::from(ExpandedDifficulty::from(U256::MAX));
    let mut read_state1 = read_state.clone();
    let mock_read_state_request_handler = async move {
        read_state1
            .expect_request_that(|req| matches!(req, ReadRequest::ChainInfo))
            .await
            .respond(ReadResponse::ChainInfo(GetBlockTemplateChainInfo {
                expected_difficulty: fake_difficulty,
                tip_height: fake_tip_height,
                tip_hash: fake_tip_hash,
                cur_time: fake_cur_time,
                min_time: fake_min_time,
                max_time: fake_max_time,
                chain_history_root: fake_history_tree(&Mainnet).hash(),
                chain_value_pools: Default::default(),
            }));
    };

    let get_difficulty_fut = rpc.get_difficulty();
    let (get_difficulty, ..) = tokio::join!(get_difficulty_fut, mock_read_state_request_handler,);

    // Our implementation is slightly different to `zcashd`, so we require 6 significant figures
    // of accuracy in our unit tests. (Most clients will hide more than 2-3.)
    assert_eq!(format!("{:.9}", get_difficulty.unwrap()), "0.000122072");

    // Fake the ChainInfo response: difficulty limit - smallest valid difficulty
    let pow_limit = Mainnet.target_difficulty_limit();
    let fake_difficulty = pow_limit.into();
    let mut read_state2 = read_state.clone();
    let mock_read_state_request_handler = async move {
        read_state2
            .expect_request_that(|req| matches!(req, ReadRequest::ChainInfo))
            .await
            .respond(ReadResponse::ChainInfo(GetBlockTemplateChainInfo {
                expected_difficulty: fake_difficulty,
                tip_height: fake_tip_height,
                tip_hash: fake_tip_hash,
                cur_time: fake_cur_time,
                min_time: fake_min_time,
                max_time: fake_max_time,
                chain_history_root: fake_history_tree(&Mainnet).hash(),
                chain_value_pools: Default::default(),
            }));
    };

    let get_difficulty_fut = rpc.get_difficulty();
    let (get_difficulty, ..) = tokio::join!(get_difficulty_fut, mock_read_state_request_handler,);

    assert_eq!(format!("{:.5}", get_difficulty.unwrap()), "1.00000");

    // Fake the ChainInfo response: fractional difficulty
    let fake_difficulty = pow_limit * 2 / 3;
    let mut read_state3 = read_state.clone();
    let mock_read_state_request_handler = async move {
        read_state3
            .expect_request_that(|req| matches!(req, ReadRequest::ChainInfo))
            .await
            .respond(ReadResponse::ChainInfo(GetBlockTemplateChainInfo {
                expected_difficulty: fake_difficulty.into(),
                tip_height: fake_tip_height,
                tip_hash: fake_tip_hash,
                cur_time: fake_cur_time,
                min_time: fake_min_time,
                max_time: fake_max_time,
                chain_history_root: fake_history_tree(&Mainnet).hash(),
                chain_value_pools: Default::default(),
            }));
    };

    let get_difficulty_fut = rpc.get_difficulty();
    let (get_difficulty, ..) = tokio::join!(get_difficulty_fut, mock_read_state_request_handler,);

    assert_eq!(format!("{:.5}", get_difficulty.unwrap()), "1.50000");

    // Fake the ChainInfo response: large integer difficulty
    let fake_difficulty = pow_limit / 4096;
    let mut read_state4 = read_state.clone();
    let mock_read_state_request_handler = async move {
        read_state4
            .expect_request_that(|req| matches!(req, ReadRequest::ChainInfo))
            .await
            .respond(ReadResponse::ChainInfo(GetBlockTemplateChainInfo {
                expected_difficulty: fake_difficulty.into(),
                tip_height: fake_tip_height,
                tip_hash: fake_tip_hash,
                cur_time: fake_cur_time,
                min_time: fake_min_time,
                max_time: fake_max_time,
                chain_history_root: fake_history_tree(&Mainnet).hash(),
                chain_value_pools: Default::default(),
            }));
    };

    let get_difficulty_fut = rpc.get_difficulty();
    let (get_difficulty, ..) = tokio::join!(get_difficulty_fut, mock_read_state_request_handler,);

    assert_eq!(format!("{:.2}", get_difficulty.unwrap()), "4096.00");
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_z_listunifiedreceivers() {
    let _init_guard = zebra_test::init();

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // invalid address
    assert!(rpc
        .z_list_unified_receivers("invalid string for an address".to_string())
        .await
        .is_err());

    // address taken from https://github.com/zcash-hackworks/zcash-test-vectors/blob/master/test-vectors/zcash/unified_address.json#L4
    let response = rpc.z_list_unified_receivers("u1l8xunezsvhq8fgzfl7404m450nwnd76zshscn6nfys7vyz2ywyh4cc5daaq0c7q2su5lqfh23sp7fkf3kt27ve5948mzpfdvckzaect2jtte308mkwlycj2u0eac077wu70vqcetkxf".to_string()).await.unwrap();
    assert_eq!(*response.orchard(), None);
    assert_eq!(
        *response.sapling(),
        Some(String::from(
            "zs1mrhc9y7jdh5r9ece8u5khgvj9kg0zgkxzdduyv0whkg7lkcrkx5xqem3e48avjq9wn2rukydkwn"
        ))
    );
    assert_eq!(
        *response.p2pkh(),
        Some(String::from("t1V9mnyk5Z5cTNMCkLbaDwSskgJZucTLdgW"))
    );
    assert_eq!(*response.p2sh(), None);

    // address taken from https://github.com/zcash-hackworks/zcash-test-vectors/blob/master/test-vectors/zcash/unified_address.json#L39
    let response = rpc.z_list_unified_receivers("u12acx92vw49jek4lwwnjtzm0cssn2wxfneu7ryj4amd8kvnhahdrq0htsnrwhqvl92yg92yut5jvgygk0rqfs4lgthtycsewc4t57jyjn9p2g6ffxek9rdg48xe5kr37hxxh86zxh2ef0u2lu22n25xaf3a45as6mtxxlqe37r75mndzu9z2fe4h77m35c5mrzf4uqru3fjs39ednvw9ay8nf9r8g9jx8rgj50mj098exdyq803hmqsek3dwlnz4g5whc88mkvvjnfmjldjs9hm8rx89ctn5wxcc2e05rcz7m955zc7trfm07gr7ankf96jxwwfcqppmdefj8gc6508gep8ndrml34rdpk9tpvwzgdcv7lk2d70uh5jqacrpk6zsety33qcc554r3cls4ajktg03d9fye6exk8gnve562yadzsfmfh9d7v6ctl5ufm9ewpr6se25c47huk4fh2hakkwerkdd2yy3093snsgree5lt6smejfvse8v".to_string()).await.unwrap();
    assert_eq!(
        *response.orchard(),
        Some(String::from(
            "u10c5q7qkhu6f0ktaz7jqu4sfsujg0gpsglzudmy982mku7t0uma52jmsaz8h24a3wa7p0jwtsjqt8shpg25cvyexzlsw3jtdz4v6w70lv"
        ))
    );
    assert_eq!(*response.sapling(), None);
    assert_eq!(
        *response.p2pkh(),
        Some(String::from("t1dMjwmwM2a6NtavQ6SiPP8i9ofx4cgfYYP"))
    );
    assert_eq!(*response.p2sh(), None);
}

/// Check that `z_listunifiedreceivers` rejects shielded receivers whose typecode and
/// length are valid but whose transmission key is not a canonical curve point.
///
/// The unified-address decoder validates only the typecode and length of inner receivers,
/// not their contents, so this used to reach `sapling_crypto::PaymentAddress::from_bytes`
/// returning `None` and then panic on `.expect(...)`. Under `panic = "abort"` (Zebra's
/// release and dev profiles) that aborts the process.
///
/// Regression test for
/// [GHSA-c8w6-x74f-vmg3](https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-c8w6-x74f-vmg3).
#[tokio::test(flavor = "multi_thread")]
async fn rpc_z_listunifiedreceivers_rejects_bad_shielded_receivers() {
    use zcash_address::unified::{Address as UnifiedAddress, Encoding, Receiver, Revision, Uitem};

    let _init_guard = zebra_test::init();

    // Construct a Sapling receiver whose 43 bytes pass the typecode/length checks
    // performed by `unified::Encoding::decode`, but whose trailing 32 bytes are not a
    // canonical Jubjub `DiversifiedTransmissionKey`. `0xFF` * 32 is the simplest such
    // value: `sapling_crypto::PaymentAddress::from_bytes` returns `None`.
    let mut bad_sapling = [0u8; 43];
    bad_sapling[..11].copy_from_slice(&[0x11; 11]);
    bad_sapling[11..].copy_from_slice(&[0xFF; 32]);

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    for receiver in [
        Receiver::Sapling(bad_sapling),
        Receiver::Orchard([0xFF; 43]),
    ] {
        let encoded = UnifiedAddress::try_from_items(Revision::R0, vec![Uitem::Data(receiver)])
            .expect("unified container construction does not validate inner bytes")
            .encode(&NetworkType::Main);
        let error = rpc
            .z_list_unified_receivers(encoded)
            .await
            .expect_err("malformed shielded receivers must be rejected");
        assert_eq!(
            error.code(),
            i32::from(crate::server::error::LegacyCode::InvalidParameter),
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_addnode() {
    let _init_guard = zebra_test::init();
    let network = Network::Testnet(Arc::new(
        testnet::Parameters::new_regtest(Default::default())
            .expect("failed to build regtest parameters"),
    ));

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let (state, read_state, tip, _) = zebra_state::init_test_services(&Mainnet).await;

    let (block_verifier_router, _, _, _) = zebra_consensus::router::init_test(
        zebra_consensus::Config::default(),
        &network,
        state.clone(),
    )
    .await;

    //let mock_address_book = MockAddressBookPeers::default();
    let mock_address_book =
        zebra_network::address_book_peers::mock::SharedMockAddressBookPeers::default();

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        network,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        block_verifier_router,
        MockSyncStatus::default(),
        tip.clone(),
        mock_address_book,
        rx,
        None,
    );

    let get_peer_info = rpc
        .get_peer_info()
        .await
        .expect("We should have an array of addresses");

    assert_eq!(get_peer_info, []);

    let addr = PeerSocketAddr::from_str("127.0.0.1:9999").unwrap();

    // Call `add_node`
    rpc.add_node(addr, AddNodeCommand::Add)
        .await
        .expect("We should have an array of addresses");

    let get_peer_info = rpc
        .get_peer_info()
        .await
        .expect("We should have an array of addresses");

    assert_eq!(get_peer_info.len(), 1);
    let peer = &get_peer_info[0];
    assert_eq!(peer.addr(), addr);
    assert!(!peer.inbound());
    assert_eq!(peer.pingtime(), &Some(0.1f64));
    assert_eq!(peer.pingwait(), &None);
    assert_eq!(peer.services().as_str(), "0000000000000000");
    assert_eq!(peer.banscore(), 0);
    assert_eq!(peer.connection_state().as_str(), "connected");
    assert!(peer.lastrecv() > 0);

    mempool.expect_no_requests().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_gettxout() {
    let _init_guard = zebra_test::init();

    // Create a continuous chain of mainnet blocks from genesis
    let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
        .values()
        .map(|block_bytes| block_bytes.zcash_deserialize_into().unwrap())
        .collect();

    let mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let (state, read_state, _, _) = zebra_state::populated_state(blocks.clone(), &Mainnet).await;

    let (tip, tip_sender) = MockChainTip::new();
    tip_sender.send_best_tip_height(Height(10));

    // Init RPC
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // TODO: Create a mempool test

    // Build a state test for all transactions
    let run_test_case = |_block_idx: usize, _block: Arc<Block>, tx: Arc<Transaction>| {
        let read_state = read_state.clone();
        let txid = tx.hash();
        let hex_txid = txid.encode_hex::<String>();

        let get_tx_out_req = rpc.get_tx_out(hex_txid.clone(), 0u32, Some(false));

        async move {
            let response = get_tx_out_req.await;
            let get_tx_output = response.expect("We should have a GetTxOut struct");

            let output_object = get_tx_output.0.unwrap();
            assert_eq!(
                output_object.value(),
                crate::methods::types::zec::Zec::from(tx.outputs()[0].value()).lossy_zec()
            );
            assert_eq!(
                output_object.script_pub_key().hex().as_raw_bytes(),
                tx.outputs()[0].lock_script.as_raw_bytes()
            );
            let depth_response = read_state
                .oneshot(zebra_state::ReadRequest::Depth(_block.hash()))
                .await
                .expect("state request should succeed");

            let zebra_state::ReadResponse::Depth(depth) = depth_response else {
                panic!("unexpected response to Depth request");
            };

            let expected_confirmations = 1 + depth.expect("depth should be Some");
            assert_eq!(output_object.confirmations(), expected_confirmations);
        }
    };

    // Run the tests for all transactions except the genesis block's coinbase
    for (block_idx, block) in blocks.iter().enumerate().skip(1) {
        for tx in block.transactions.iter() {
            run_test_case(block_idx, block.clone(), tx.clone()).await;
        }
    }

    // The queue task should continue without errors or panics
    let rpc_tx_queue_task_result = rpc_tx_queue.now_or_never();
    assert!(rpc_tx_queue_task_result.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_get_standard_fee() {
    let _init_guard = zebra_test::init();

    // The fee applies to the block after the tip, so Mainnet switches at a tip one block below
    // the activation height.
    let tip_heights = [
        None,
        Some(Height(3_589_998)),
        Some(Height(3_589_999)),
        Some(Height(3_590_000)),
    ];

    for (network, expected_fees) in [
        (Mainnet, [5000, 5000, 1000, 1000]),
        (Network::new_default_testnet(), [1000; 4]),
        (Network::new_regtest(Default::default()), [1000; 4]),
    ] {
        let mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
        let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
        let read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

        let (tip, tip_sender) = MockChainTip::new();

        let (_tx, rx) = tokio::sync::watch::channel(None);
        let (rpc, _rpc_tx_queue) = RpcImpl::new(
            network.clone(),
            Default::default(),
            Default::default(),
            "0.0.1",
            "RPC test",
            Buffer::new(mempool.clone(), 1),
            Buffer::new(state.clone(), 1),
            Buffer::new(read_state.clone(), 1),
            MockService::build().for_unit_tests(),
            MockSyncStatus::default(),
            tip,
            MockAddressBookPeers::default(),
            rx,
            None,
        );

        for (tip_height, expected_fee) in tip_heights.into_iter().zip(expected_fees) {
            tip_sender.send_best_tip_height(tip_height);

            let response = rpc
                .get_standard_fee()
                .await
                .expect("get_standard_fee should succeed");

            assert_eq!(
                response.standard_fee(),
                expected_fee,
                "{network} with tip {tip_height:?}"
            );
            assert_eq!(response.version(), 0);
        }
    }
}

/// `getblocksubsidy` must report the funding stream metadata era of the height's active upgrade,
/// on both sides of the NU6 boundary.
///
/// An exact `== Nu6` comparison falls back to pre-NU6 metadata on NU6.1 and later, which became
/// the default Mainnet behaviour at the NU6.3 activation height. The NU5 row pins the other side
/// of the boundary, so the check cannot be widened past NU6 either.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_getblocksubsidy_major_grants_metadata_across_nu6_boundary() {
    let _init_guard = zebra_test::init();

    let mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    // The label that `FundingStreamReceiver::MajorGrants` carries in each era.
    const PRE_NU6_MAJOR_GRANTS: &str = "Major Grants";
    const POST_NU6_MAJOR_GRANTS: &str = "Zcash Community Grants NU6";

    for (upgrade, expected_recipient) in [
        (NetworkUpgrade::Nu5, PRE_NU6_MAJOR_GRANTS),
        (NetworkUpgrade::Nu6, POST_NU6_MAJOR_GRANTS),
        (NetworkUpgrade::Nu6_1, POST_NU6_MAJOR_GRANTS),
        (NetworkUpgrade::Nu6_2, POST_NU6_MAJOR_GRANTS),
        (NetworkUpgrade::Nu6_3, POST_NU6_MAJOR_GRANTS),
    ] {
        let Some(height) = upgrade.activation_height(&Mainnet) else {
            continue;
        };

        let response = rpc
            .get_block_subsidy(Some(height.0))
            .await
            .expect("getblocksubsidy should succeed at an activated upgrade height");

        // Match on either label, so a response with no major grants stream fails loudly instead
        // of letting the assertion below pass vacuously.
        let major_grants = response
            .funding_streams()
            .iter()
            .find(|stream| {
                stream.recipient() == PRE_NU6_MAJOR_GRANTS
                    || stream.recipient() == POST_NU6_MAJOR_GRANTS
            })
            .unwrap_or_else(|| {
                panic!(
                    "{upgrade:?} at height {height:?} must return a major grants funding stream, \
                     otherwise this test cannot detect the metadata era; got: {:?}",
                    response.funding_streams()
                )
            });

        assert_eq!(
            major_grants.recipient(),
            expected_recipient,
            "{upgrade:?} at height {height:?} must use the {expected_recipient:?} label"
        );
    }
}

/// From the NSM reissuance height, `getblocksubsidy` returns the scheduled
/// block subsidy plus the additional subsidy for the NSM value balance after the parent block, and
/// returns an error if the parent block isn't in the state yet.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_getblocksubsidy_nsm() {
    use zebra_chain::{
        block::Height,
        parameters::{
            subsidy::{additional_block_subsidy, scheduled_block_subsidy},
            testnet::{ConfiguredActivationHeights, RegtestParameters},
        },
        value_balance::ValueBalance,
    };

    use crate::methods::types::zec::Zec;

    let _init_guard = zebra_test::init();

    let network = zebra_chain::parameters::Network::new_regtest(RegtestParameters {
        activation_heights: ConfiguredActivationHeights {
            nu5: Some(1),
            nu6: Some(1),
            nu6_3: Some(1),
            nu7: Some(10),
            ..Default::default()
        },
        nsm_reissuance_height: Some(Height(10)),
        ..Default::default()
    });

    let mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _rpc_tx_queue) = RpcImpl::new(
        network.clone(),
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    let height = Height(12);
    let parent = (height - 1).unwrap();
    let nsm_value_balance = Amount::<NonNegative>::try_from(1_000_000_000).unwrap();
    let mut parent_pools = ValueBalance::<NonNegative>::zero();
    parent_pools.set_nsm_amount(nsm_value_balance);

    let get_block_subsidy = tokio::spawn({
        let rpc = rpc.clone();
        async move { rpc.get_block_subsidy(Some(height.0)).await }
    });
    read_state
        .expect_request(ReadRequest::BlockInfo(parent.into()))
        .await
        .respond(ReadResponse::BlockInfo(Some(BlockInfo::new(
            parent_pools,
            0,
        ))));
    let subsidy = get_block_subsidy
        .await
        .expect("getblocksubsidy should not panic")
        .expect("getblocksubsidy should succeed after activation");

    assert_eq!(
        subsidy.total_block_subsidy,
        Zec::from(
            (scheduled_block_subsidy(height, &network).unwrap()
                + additional_block_subsidy(height, &network, nsm_value_balance))
            .unwrap()
        ),
    );

    // The parent of a height more than one past the tip isn't in the state yet.
    let get_block_subsidy =
        tokio::spawn(async move { rpc.get_block_subsidy(Some(height.0 + 10)).await });
    read_state
        .expect_request(ReadRequest::BlockInfo(Height(height.0 + 9).into()))
        .await
        .respond(ReadResponse::BlockInfo(None));
    let error = get_block_subsidy
        .await
        .expect("getblocksubsidy should not panic")
        .expect_err("getblocksubsidy should fail without the parent block");

    assert_eq!(error.code(), i32::from(server::error::LegacyCode::Misc));
}

/// A template published during a cache wait must be checked against the new committed tip.
#[tokio::test(flavor = "multi_thread")]
async fn getblocktemplate_rechecks_the_tip_after_waiting_for_a_template() {
    let _init_guard = zebra_test::init();

    let net = Network::Mainnet;

    let mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    let mut mock_sync_status = MockSyncStatus::default();
    mock_sync_status.set_is_close_to_tip(true);

    let mining_conf = mining::Config {
        miner_address: Some(ZcashAddress::from_transparent_p2pkh(
            NetworkType::from(NetworkKind::from(&net)),
            [0x7e; 20],
        )),
        extra_coinbase_data: None,
        miner_memo: None,
        internal_miner: false,
    };

    let tip_height = NetworkUpgrade::Nu5
        .activation_height(&net)
        .expect("nu5 activation height");
    let tip_hash =
        Hash::from_hex("0000000000d723156d9b65ffcf4984da7a19675ed7e2f06d9e5d5188af087bf8").unwrap();

    // The block the state commits while the call below is waiting.
    let committed_height = tip_height.next().expect("height is below Height::MAX");
    let committed_hash =
        Hash::from_hex("0000000000b6a5024aa412120b684a509ba8fd57e01de07bc2a84e4d3719a9f1").unwrap();

    let (mock_tip, mock_tip_sender) = MockChainTip::new();
    mock_tip_sender.send_best_tip_height(tip_height);
    mock_tip_sender.send_best_tip_hash(tip_hash);
    mock_tip_sender.send_best_tip_block_time(chrono::Utc::now());

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        net.clone(),
        mining_conf,
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        state.clone(),
        read_state.clone(),
        MockService::build().for_unit_tests(),
        mock_sync_status,
        mock_tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    let cache = rpc
        .gbt
        .template_cache()
        .expect("the miner params were not overridden")
        .clone();

    cache.publish(template_extending(&net, tip_height, Hash([0x11; 32])));

    let waiting = rpc.precomputed_template_for_state_tip(&cache);
    tokio::pin!(waiting);

    tokio::select! {
        biased;
        _ = &mut waiting => panic!("the cache doesn't contain a template for the tip yet"),
        request = read_state.expect_request(ReadRequest::Tip) => {
            request.respond(ReadResponse::Tip(Some((tip_height, tip_hash))));
        }
    }

    // Consume the first reply, leaving the call waiting for a template, before moving the tip.
    assert!(futures::poll!(&mut waiting).is_pending());
    cache.publish(template_extending(&net, tip_height, tip_hash));

    tokio::select! {
        biased;
        _ = &mut waiting => panic!("a template for the superseded tip must not be served"),
        request = read_state.expect_request(ReadRequest::Tip) => {
            request.respond(ReadResponse::Tip(Some((committed_height, committed_hash))));
        }
    }

    assert!(futures::poll!(&mut waiting).is_pending());
    cache.publish(template_extending(&net, committed_height, committed_hash));

    let (served, ()) = tokio::join!(waiting, async {
        read_state
            .expect_request(ReadRequest::Tip)
            .await
            .respond(ReadResponse::Tip(Some((committed_height, committed_hash))));
    },);
    assert_eq!(
        served
            .expect("the new tip's template should be served")
            .previous_block_hash,
        committed_hash,
    );
}

/// Returns a template for the block after `(tip_height, tip_hash)`, as the updater would publish.
fn template_extending(net: &Network, tip_height: Height, tip_hash: Hash) -> BlockTemplateResponse {
    let miner_params = MinerParams::from(
        Address::decode(
            net,
            mining::default_miner_address(net.kind(), &mining::MinerAddressType::Transparent),
        )
        .expect("hard-coded transparent address is valid"),
    );

    let chain_info = GetBlockTemplateChainInfo {
        expected_difficulty: CompactDifficulty::from(ExpandedDifficulty::from(U256::one())),
        tip_height,
        tip_hash,
        cur_time: DateTime32::now(),
        min_time: DateTime32::now().saturating_sub(Duration32::from_seconds(11)),
        max_time: DateTime32::now().saturating_add(Duration32::from_minutes(90)),
        chain_history_root: fake_history_tree(net).hash(),
        chain_value_pools: Default::default(),
    };

    let long_poll_id = LongPollInput::new(
        chain_info.tip_height,
        chain_info.tip_hash,
        chain_info.max_time,
        std::iter::empty(),
    )
    .generate_id();

    BlockTemplateResponse::new_internal(
        net,
        &CoinbaseCache::default(),
        &miner_params,
        &chain_info,
        long_poll_id,
        vec![],
        None,
    )
    .unwrap()
}

/// A contended address book must not prevent other RPC runtime tasks from progressing.
#[tokio::test(flavor = "current_thread")]
async fn rpc_getnetworkinfo_does_not_block_on_address_book_contention() {
    use std::{sync::mpsc, time::Duration};

    let _init_guard = zebra_test::init();

    let address_book = Arc::new(std::sync::Mutex::new(zebra_network::AddressBook::new(
        ([127, 0, 0, 1], Mainnet.default_port()).into(),
        &Mainnet,
        zebra_network::constants::DEFAULT_MAX_CONNS_PER_IP,
        tracing::Span::none(),
    )));

    let (_log_tx, log_rx) = tokio::sync::watch::channel(None);
    let (rpc, _rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(MockService::build().for_unit_tests::<_, _, BoxError>(), 1),
        Buffer::new(MockService::build().for_unit_tests::<_, _, BoxError>(), 1),
        Buffer::new(MockService::build().for_unit_tests::<_, _, BoxError>(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        address_book.clone(),
        log_rx,
        None,
    );

    let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let lock_holder = std::thread::spawn(move || {
        let guard = address_book
            .lock()
            .expect("no previous holder poisoned the mutex");
        locked_tx.send(()).expect("test is waiting for the lock");

        // An OS-thread watchdog releases the mutex even if the only async worker blocks.
        let progress = release_rx.recv_timeout(Duration::from_secs(5));
        drop(guard);
        progress
    });

    tokio::time::timeout(Duration::from_secs(10), locked_rx)
        .await
        .expect("lock holder should start within the timeout")
        .expect("lock holder should signal that it holds the mutex");

    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let request = tokio::spawn(async move {
        started_tx.send(()).expect("test is waiting for the RPC");
        rpc.get_network_info().await
    });

    // On this single-thread runtime, the RPC must yield before this task can resume.
    tokio::time::timeout(Duration::from_secs(10), started_rx)
        .await
        .expect("RPC task should start within the timeout")
        .expect("RPC task should signal that it started");
    let _ = release_tx.send(());
    lock_holder
        .join()
        .expect("lock holder should not panic")
        .expect("RPC blocked the async worker until the address-book watchdog expired");

    let response = tokio::time::timeout(Duration::from_secs(10), request)
        .await
        .expect("RPC should complete after the mutex is released")
        .expect("RPC task should not panic")
        .expect("RPC should succeed");
    assert_eq!(response.connections, 0);
}

/// The NSM value balance is monitored from the block before NU7 activation, also when it is
/// zero, and not before.
#[test]
fn nsm_value_balance_is_monitored_from_the_block_before_nu7_activation() {
    let nu7 = NetworkUpgrade::Nu7
        .activation_height(&Mainnet)
        .expect("NU7 is scheduled on Mainnet");
    let before_nu7 = nu7.previous().expect("NU7 does not activate at genesis");

    let monitored = |height, zat| {
        GetBlockchainInfoBalance::nsm(&Mainnet, height, balance_zat(zat), None).monitored()
    };

    assert!(monitored(nu7, 0));
    assert!(monitored(before_nu7, 0));
    assert!(!monitored(before_nu7.previous().expect("valid height"), 0));
}

/// Verbose `getblock` reports ZIP 237's NSM value balance at NU7 - 1 and NU7, although the state
/// credits `INITIAL_NSM_VALUE_BALANCE` in the NU7 activation block.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_getblock_reports_the_initial_nsm_value_balance_before_nu7_activation() {
    let _init_guard = zebra_test::init();

    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into()
        .unwrap();
    let nu7 = NetworkUpgrade::Nu7
        .activation_height(&Mainnet)
        .expect("NU7 is scheduled on Mainnet");
    let before_nu7 = nu7.previous().expect("NU7 does not activate at genesis");
    let initial = i64::from(Mainnet.initial_nsm_value_balance());

    // (height, stored parent NSM, stored block NSM, reported NSM, reported change), in zatoshis.
    let cases = [
        (before_nu7, 0, 0, initial, initial),
        (nu7, 0, initial - 7, initial - 7, -7),
    ];

    for (height, parent_nsm, nsm, reported, reported_change) in cases {
        let obj = getblock_with_block_info(
            block.clone(),
            1,
            height,
            Some(block_info_with_balances(0, 0, parent_nsm)),
            block_info_with_balances(0, 0, nsm),
        )
        .await;

        let nsm_balance = obj.nsm_value_balance.as_ref().expect("has the NSM balance");
        assert!(nsm_balance.monitored());
        assert_eq!(nsm_balance.chain_value_zat(), balance_zat(reported));
        assert_eq!(
            nsm_balance.value_delta_zat(),
            Some(change_zat(reported_change))
        );
    }
}

/// Verbose `getblock` reports the block's NSM value balance and its signed change to it, separately
/// from the value pools' changes, for increases and decreases.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_getblock_reports_nonzero_nsm_changes() {
    let _init_guard = zebra_test::init();

    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into()
        .unwrap();
    let after_nu7 = (NetworkUpgrade::Nu7
        .activation_height(&Mainnet)
        .expect("NU7 is scheduled on Mainnet")
        + 1)
    .expect("valid height");

    // (parent Orchard, parent NSM, block Orchard, block NSM, NSM change in ZEC), in zatoshis.
    let cases = [
        // The NSM value balance increases, and the Orchard pool increases by a different amount.
        (700_000_000, 100_000_000, 1_000_000_000, 350_000_000, 2.5),
        // The NSM value balance decreases, and the Orchard pool decreases by a different amount.
        (1_000_000_000, 350_000_000, 950_000_000, 125_000_000, -2.25),
    ];

    for (parent_orchard, parent_nsm, orchard, nsm, nsm_change_zec) in cases {
        for verbosity in 1..=3 {
            let obj = getblock_with_block_info(
                block.clone(),
                verbosity,
                after_nu7,
                Some(block_info_with_balances(0, parent_orchard, parent_nsm)),
                block_info_with_balances(0, orchard, nsm),
            )
            .await;

            let nsm_balance = obj
                .nsm_value_balance
                .as_ref()
                .expect("the response has the NSM balance");
            assert_eq!(nsm_balance.id(), "nsm");
            assert!(nsm_balance.monitored());
            assert_eq!(nsm_balance.chain_value_zat(), balance_zat(nsm));
            assert_eq!(
                nsm_balance.value_delta_zat(),
                Some(change_zat(nsm - parent_nsm))
            );

            let orchard_pool = value_pool(&obj, "orchard");
            assert_eq!(orchard_pool.chain_value_zat(), balance_zat(orchard));
            assert_eq!(
                orchard_pool.value_delta_zat(),
                Some(change_zat(orchard - parent_orchard))
            );

            // The NSM value balance is not part of the supply.
            assert_eq!(
                obj.chain_supply
                    .as_ref()
                    .expect("the response has the chain supply")
                    .chain_value_zat(),
                balance_zat(orchard)
            );

            let json = serde_json::to_value(&obj).expect("the response serializes");
            let nsm_json = &json["nsmValueBalance"];
            assert_eq!(nsm_json["chainValueZat"], serde_json::json!(nsm));
            assert_eq!(
                nsm_json["valueDeltaZat"],
                serde_json::json!(nsm - parent_nsm)
            );
            assert_eq!(nsm_json["valueDelta"], serde_json::json!(nsm_change_zec));
            assert_eq!(nsm_json["monitored"], serde_json::json!(true));
        }
    }
}

/// An `RpcImpl` built with rejected shielded pools pays the first miner address receiver outside
/// them in its block templates, and returns an error when there is none, as for an Orchard-only
/// address before NU6.3. `generatetoaddress` does the same for the address it is given. The node
/// still accepts a block whose coinbase pays one of those pools.
#[tokio::test(flavor = "multi_thread")]
async fn rejected_shielded_pools_change_block_templates_not_block_validity() {
    use ShieldedPool::{Orchard, Sapling};

    let _init_guard = zebra_test::init();
    let network = test_networks::with_activations(testnet::ConfiguredActivationHeights {
        nu5: Some(1),
        ..Default::default()
    });
    let unified = mining::default_miner_address(network.kind(), &mining::MinerAddressType::Unified);
    let genesis = zebra_chain::block::genesis::regtest_genesis_block();
    let genesis_hash = genesis.hash();
    let (state, read_state, tip, _) = zebra_state::populated_state([genesis], &network).await;
    let (block_verifier_router, _, _, _) =
        zebra_consensus::router::init_test(Default::default(), &network, state.clone()).await;
    let mined_blocks = crate::SubmitBlockChannel::new();
    let mempool = tower::service_fn(move |_: mempool::Request| async move {
        Ok::<_, BoxError>(mempool::Response::FullTransactions {
            transactions: vec![],
            transaction_dependencies: Default::default(),
            last_seen_tip_hash: genesis_hash,
        })
    });
    let rpc_with = |config: mining::Config, pools| {
        RpcImpl::new_with_options(
            network.clone(),
            config,
            false,
            "0.0.1",
            "RPC test",
            mempool,
            state.clone(),
            read_state.clone(),
            block_verifier_router.clone(),
            MockSyncStatus::default(),
            tip.clone(),
            MockAddressBookPeers::default(),
            tokio::sync::watch::channel(None).1,
            Some(mined_blocks.sender()),
            pools,
        )
        .0
    };
    let rpc = |address: &str, pools| {
        let miner_address = Some(address.parse().unwrap());
        rpc_with(
            mining::Config {
                miner_address,
                ..Default::default()
            },
            pools,
        )
    };

    let template = rpc(unified, vec![Orchard]).get_block_template(None).await;
    let template = template.unwrap().try_into_template().unwrap();
    let block = proposal_block_from_template(&template, None, &network).unwrap();
    assert!(block.transactions[0].has_sapling_shielded_data());
    let orchard = "uregtest1pszqlgxaf5w8mu2yd9uygg8cswp0ec4f7eejqnqc35tztw4tk0sxnt3pym2f3s2872cy2ruuc5n8y9cen5q6ngzlmzu8ztrjesv8zm9j";
    let result = rpc(orchard, vec![Orchard]).get_block_template(None).await;
    assert!(matches!(result, Err(error) if error.message().contains("construct coinbase tx")));

    // `generatetoaddress` pays its own address under the same pools, also on a node that has no
    // miner address.
    for rpc in [
        rpc(unified, vec![Orchard]),
        rpc_with(mining::Config::default(), vec![Orchard]),
    ] {
        let result = rpc.generate_to_address(1, orchard.to_string()).await;
        let named = "rejected shielded pools (orchard)";
        assert!(
            matches!(&result, Err(error) if error.message().contains(named)),
            "{result:?}"
        );
    }
    let bytes = HexData(block.zcash_serialize_to_vec().unwrap());
    let response = rpc(unified, vec![Sapling]).submit_block(bytes, None).await;
    assert_eq!(response, Ok(SubmitBlockResponse::Accepted));
}

#[tokio::test(flavor = "multi_thread")]
async fn generate_propagates_inner_rpc_errors() {
    #[derive(Clone)]
    struct FailingVerifier;

    impl tower::Service<zebra_consensus::Request> for FailingVerifier {
        type Response = block::Hash;
        type Error = BoxError;
        type Future = std::future::Ready<std::result::Result<Self::Response, Self::Error>>;

        fn poll_ready(
            &mut self,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::result::Result<(), Self::Error>> {
            std::task::Poll::Ready(Err("verifier unavailable".into()))
        }

        fn call(&mut self, _req: zebra_consensus::Request) -> Self::Future {
            unreachable!("submit_block fails in poll_ready before calling the verifier")
        }
    }

    let _init_guard = zebra_test::init();
    let network = test_networks::with_activations(testnet::ConfiguredActivationHeights {
        nu5: Some(1),
        ..Default::default()
    });
    let genesis = zebra_chain::block::genesis::regtest_genesis_block();
    let genesis_hash = genesis.hash();
    let (state, read_state, tip, _) = zebra_state::populated_state([genesis], &network).await;
    let mined_blocks = crate::SubmitBlockChannel::new();
    let mempool = tower::service_fn(move |_: mempool::Request| async move {
        Ok::<_, BoxError>(mempool::Response::FullTransactions {
            transactions: vec![],
            transaction_dependencies: Default::default(),
            last_seen_tip_hash: genesis_hash,
        })
    });
    let rpc_with = |miner_address: Option<&str>, pools| {
        RpcImpl::new_with_options(
            network.clone(),
            mining::Config {
                miner_address: miner_address.map(|address| address.parse().unwrap()),
                ..Default::default()
            },
            false,
            "0.0.1",
            "RPC test",
            mempool,
            state.clone(),
            read_state.clone(),
            FailingVerifier,
            MockSyncStatus::default(),
            tip.clone(),
            MockAddressBookPeers::default(),
            tokio::sync::watch::channel(None).1,
            Some(mined_blocks.sender()),
            pools,
        )
        .0
    };

    // `generate` propagates non-`-1` `getblocktemplate` errors unchanged.
    let unconfigured = rpc_with(None, vec![]);
    let expected_template_err = unconfigured.get_block_template(None).await.unwrap_err();
    let generate_err = unconfigured.generate(1).await.unwrap_err();
    assert_eq!(generate_err, expected_template_err);
    assert_eq!(generate_err.code(), 0);

    // `generatetoaddress` propagates `getblocktemplate` errors unchanged.
    let orchard = "uregtest1pszqlgxaf5w8mu2yd9uygg8cswp0ec4f7eejqnqc35tztw4tk0sxnt3pym2f3s2872cy2ruuc5n8y9cen5q6ngzlmzu8ztrjesv8zm9j";
    let expected_coinbase_err = rpc_with(Some(orchard), vec![ShieldedPool::Orchard])
        .get_block_template(None)
        .await
        .unwrap_err();
    let generate_to_address_err = rpc_with(None, vec![ShieldedPool::Orchard])
        .generate_to_address(1, orchard.to_string())
        .await
        .unwrap_err();
    assert_eq!(generate_to_address_err, expected_coinbase_err);

    // `generate` propagates `submitblock` errors unchanged.
    let unified = mining::default_miner_address(network.kind(), &mining::MinerAddressType::Unified);
    let submit_err = rpc_with(Some(unified), vec![])
        .generate(1)
        .await
        .unwrap_err();
    assert_eq!(
        submit_err,
        ErrorObject::owned(0, "verifier unavailable", None::<()>)
    );
}

/// From NU8, block templates have a V7 coinbase ([ZIP 248]), and are valid proposals and accepted
/// blocks: for a miner that is paid in the Ironwood pool or transparently, until after the end of the
/// lockbox funding stream. A miner that is paid in the Sapling pool before NU8 is paid at its
/// transparent receiver from NU8 ([ZIP 219]).
///
/// A block that pays a lockbox disbursement keeps a coinbase of an earlier version. From the NSM
/// reissuance height, the state checks the block subsidy instead of the block verifier.
///
/// [ZIP 219]: https://zips.z.cash/zip-0219
/// [ZIP 248]: https://zips.z.cash/zip-0248
#[tokio::test(flavor = "multi_thread")]
async fn block_templates_have_a_v7_coinbase_from_nu8() {
    for nsm_reissuance in [false, true] {
        for miner_pool in ["ironwood", "sapling", "transparent"] {
            mine_block_templates_across_nu8(miner_pool, false, nsm_reissuance).await;
        }
        mine_block_templates_across_nu8("transparent", true, nsm_reissuance).await;
    }
}

/// Mines block templates on a Regtest chain, and checks them as
/// [`block_templates_have_a_v7_coinbase_from_nu8`] describes.
///
/// With a `lockbox_disbursement`, NU6.1 activates at the NU8 height and its block pays one.
async fn mine_block_templates_across_nu8(
    miner_pool: &str,
    lockbox_disbursement: bool,
    nsm_reissuance: bool,
) {
    use zebra_chain::{
        block::genesis::regtest_genesis_block,
        parameters::{
            subsidy::FundingStreamReceiver::Deferred,
            testnet::{
                ConfiguredFundingStreamRecipient, ConfiguredFundingStreams,
                ConfiguredLockboxDisbursement,
            },
        },
    };

    use crate::{
        config::mining::ZEBRA_COINBASE_MARKER,
        methods::types::get_block_template::BlockProposalResponse,
    };

    /// The NU8 activation height.
    const NU8: u32 = 2;
    /// The height after the last block of the lockbox funding stream.
    const STREAM_END: u32 = 4;

    let _init_guard = zebra_test::init();

    let (activation_heights, nu7) = if lockbox_disbursement {
        let heights = testnet::ConfiguredActivationHeights {
            nu6: Some(1),
            nu6_1: Some(NU8),
            nu8: Some(NU8),
            ..Default::default()
        };
        (heights, NU8)
    } else {
        let heights = testnet::ConfiguredActivationHeights {
            nu7: Some(1),
            nu8: Some(NU8),
            ..Default::default()
        };
        (heights, 1)
    };
    let disbursement = ConfiguredLockboxDisbursement {
        address: ZcashAddress::from_transparent_p2pkh(NetworkType::Regtest, [9; 20]).to_string(),
        amount: Amount::try_from(1_000).unwrap(),
    };
    let net = Network::new_regtest(testnet::RegtestParameters {
        activation_heights,
        funding_streams: Some(vec![ConfiguredFundingStreams {
            height_range: Some(Height(1)..Height(STREAM_END)),
            recipients: Some(vec![ConfiguredFundingStreamRecipient {
                numerator: 12,
                ..ConfiguredFundingStreamRecipient::new_for(Deferred)
            }]),
        }]),
        lockbox_disbursements: Some(
            lockbox_disbursement
                .then_some(disbursement)
                .into_iter()
                .collect(),
        ),
        initial_nsm_value_balance: nsm_reissuance.then(|| Amount::try_from(2_000_000_000).unwrap()),
        nsm_reissuance_height: nsm_reissuance.then_some(Height(nu7)),
        ..Default::default()
    });

    let unified = mining::default_miner_address(net.kind(), &mining::MinerAddressType::Unified);
    let Some(Address::Unified(unified)) = Address::decode(&net, unified) else {
        panic!("the hard-coded unified address is valid");
    };
    let miner = match miner_pool {
        "ironwood" => Address::Unified(unified),
        "sapling" => {
            let (sapling, transparent) = (
                unified.sapling(),
                unified
                    .transparent()
                    .and_then(zcash_keys::address::TransparentReceiver::legacy),
            );
            let receivers = zcash_keys::address::UnifiedAddress::from_receivers(
                None,
                sapling.cloned(),
                transparent.cloned(),
                None,
                None,
            );
            Address::Unified(Box::new(receivers.unwrap()))
        }
        _ => Address::from(
            *unified
                .transparent()
                .and_then(zcash_keys::address::TransparentReceiver::legacy)
                .unwrap(),
        ),
    };

    let (state, read_state, tip, _) =
        zebra_state::populated_state([regtest_genesis_block()], &net).await;
    let (verifier, _, _, _) =
        zebra_consensus::router::init_test(Default::default(), &net, state.clone()).await;
    // A mempool that isn't on the chain tip gives a template without mempool transactions.
    let mempool = tower::service_fn(|_request| async {
        Ok::<_, BoxError>(mempool::Response::FullTransactions {
            transactions: vec![],
            transaction_dependencies: Default::default(),
            last_seen_tip_hash: Hash([0; 32]),
        })
    });
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let submit_block_channel = crate::SubmitBlockChannel::new();
    let (rpc, _) = RpcImpl::new(
        net.clone(),
        mining::Config {
            miner_address: Some(miner.to_zcash_address(&net)),
            extra_coinbase_data: Some("x".repeat(86).try_into().unwrap()),
            ..Default::default()
        },
        false,
        "0.0.1",
        "RPC test",
        mempool,
        state,
        read_state.clone(),
        verifier,
        MockSyncStatus::default(),
        tip,
        MockAddressBookPeers::default(),
        rx,
        Some(submit_block_channel.sender()),
    );

    for height in 1..=STREAM_END + 1 {
        let case = format!("{miner_pool} {lockbox_disbursement} {nsm_reissuance} {height}");
        let template = rpc.get_block_template(None).await.expect(&case);
        let template = template.try_into_template().unwrap();
        let block = proposal_block_from_template(&template, None, &net).unwrap();
        let coinbase = &block.transactions[0];
        assert_eq!(block.coinbase_height(), Some(Height(height)), "{case}");

        let pays_disbursement = lockbox_disbursement && height == NU8;
        let is_v7 = height >= NU8 && !pays_disbursement;
        assert_eq!(coinbase.version() == 7, is_v7, "{case}");
        assert_eq!(coinbase.inputs().is_empty(), is_v7, "{case}");
        let pays_sapling = miner_pool == "sapling" && height < NU8;
        let transparent = usize::from(miner_pool != "ironwood" && !pays_sapling);
        assert_eq!(
            (
                coinbase.has_ironwood_shielded_data(),
                coinbase.sapling_outputs().count(),
                coinbase.outputs().len()
            ),
            (
                miner_pool == "ironwood",
                usize::from(pays_sapling),
                transparent + usize::from(pays_disbursement)
            ),
            "{case}"
        );

        let data = HexData(block.zcash_serialize_to_vec().unwrap());
        let proposal = GetBlockTemplateParameters {
            mode: GetBlockTemplateRequestMode::Proposal,
            data: Some(data.clone()),
            ..Default::default()
        };
        assert_eq!(
            rpc.get_block_template(Some(proposal)).await,
            Ok(GetBlockTemplateResponse::ProposalMode(
                BlockProposalResponse::Valid
            )),
            "{case}"
        );
        let response = rpc.submit_block(data, None).await;
        assert_eq!(response, Ok(SubmitBlockResponse::Accepted), "{case}");

        // The coinbase bundle states the subsidy, 12% of it as the deposit, and the miner data,
        // which is as long as the configuration allows.
        if let Some(bundle) = coinbase.coinbase_bundle() {
            let subsidy = rpc.get_block_subsidy(Some(height)).await.unwrap();
            let subsidy = subsidy.total_block_subsidy().zatoshis().unsigned_abs();
            let deposits = bundle.lockbox_deposits().iter();
            let deposits: Vec<_> = deposits
                .map(|(id, v)| (id.to_u64(), u64::from(*v)))
                .collect();
            let deposit = (height < STREAM_END).then_some((0, subsidy * 12 / 100));
            assert_eq!(deposits, Vec::from_iter(deposit), "{case}");
            assert_eq!(u64::from(bundle.block_subsidy()), subsidy, "{case}");
            let data = format!("{ZEBRA_COINBASE_MARKER}: {}", "x".repeat(86));
            assert_eq!(bundle.coinbase_data(), data.as_bytes(), "{case}");
            assert!(bundle.miner_signals().is_none(), "{case}");
        }
    }

    // `generate` and `generatetoaddress` mine their own templates.
    let address = Address::from(TransparentAddress::PublicKeyHash([7; 20]));
    let address = address.to_zcash_address(&net).to_string();
    let mut hashes = rpc.generate(1).await.expect("`generate` mines a block");
    let to_address = rpc.generate_to_address(1, address).await;
    hashes.extend(to_address.expect("`generatetoaddress` mines a block"));
    for (height, hash) in (STREAM_END + 2..).zip(hashes) {
        let request = ReadRequest::Block(hash.hash().into());
        let ReadResponse::Block(Some(block)) = read_state.clone().oneshot(request).await.unwrap()
        else {
            panic!("the state has the block that was mined");
        };
        assert_eq!(block.coinbase_height(), Some(Height(height)));
        assert_eq!(block.transactions[0].version(), 7);
    }
}

/// From NU8, block templates are also valid blocks where the block subsidy is zero. The V7
/// coinbase ([ZIP 248]) then states no subsidy and no lockbox deposit, and pays the miner an
/// output without value: an Ironwood output, or a transparent one.
///
/// Regtest fixes its halving interval, so the network is a configured Testnet like Regtest
/// whose block subsidy halves every two blocks. A network with that interval can't have funding
/// streams. The block verifier checks the subsidy of its blocks, or the state does from the NSM
/// reissuance height.
///
/// [ZIP 248]: https://zips.z.cash/zip-0248
#[tokio::test(flavor = "multi_thread")]
async fn block_templates_are_valid_without_a_block_subsidy_from_nu8() {
    use zebra_chain::{
        block::genesis::regtest_genesis_block,
        parameters::{
            subsidy::{nsm_reissuance_is_active, scheduled_block_subsidy},
            Magic,
        },
    };

    use crate::methods::types::get_block_template::BlockProposalResponse;

    /// The NU7 activation height. The block subsidy is zero from an earlier height.
    const NU7: u32 = 70;

    /// The NU8 activation height.
    const NU8: u32 = 72;

    let _init_guard = zebra_test::init();

    for nsm_reissuance in [false, true] {
        let mut parameters = testnet::Parameters::build()
            .with_network_name("ShortHalvingTestnet")
            .and_then(|parameters| parameters.with_network_magic(Magic([0x5a; 4])))
            .and_then(|parameters| parameters.with_genesis_hash(regtest_genesis_block().hash()))
            .and_then(|parameters| parameters.clear_checkpoints())
            .and_then(|parameters| {
                parameters.with_target_difficulty_limit(U256::from_big_endian(&[0x0f; 32]))
            })
            .and_then(|parameters| {
                parameters.with_activation_heights(testnet::ConfiguredActivationHeights {
                    overwinter: Some(1),
                    sapling: Some(1),
                    blossom: Some(1),
                    heartwood: Some(1),
                    canopy: Some(1),
                    nu7: Some(NU7),
                    nu8: Some(NU8),
                    ..Default::default()
                })
            })
            .and_then(|parameters| parameters.with_halving_interval(1))
            .expect("the network parameters are valid")
            .with_disable_pow(true)
            .with_slow_start_interval(Height::MIN)
            .with_lockbox_disbursements(vec![])
            .with_funding_streams(vec![]);
        if nsm_reissuance {
            parameters = parameters.with_nsm_reissuance_height(Height(NU7));
        }
        let net = parameters
            .to_network()
            .expect("the network parameters are valid");
        assert_eq!(
            scheduled_block_subsidy(Height(NU7 - 1), &net),
            Ok(Amount::zero())
        );
        assert_eq!(nsm_reissuance_is_active(Height(NU8), &net), nsm_reissuance);

        // The configured miner is paid at the Orchard receiver of its address.
        let miner = mining::default_miner_address(net.kind(), &mining::MinerAddressType::Unified);
        let (state, read_state, tip, _) =
            zebra_state::populated_state([regtest_genesis_block()], &net).await;
        let (verifier, _, _, _) =
            zebra_consensus::router::init_test(Default::default(), &net, state.clone()).await;
        let mempool = tower::service_fn(|_request| async {
            Ok::<_, BoxError>(mempool::Response::FullTransactions {
                transactions: vec![],
                transaction_dependencies: Default::default(),
                last_seen_tip_hash: Hash([0; 32]),
            })
        });
        let (_tx, rx) = tokio::sync::watch::channel(None);
        let submit_block_channel = crate::SubmitBlockChannel::new();
        let (rpc, _) = RpcImpl::new(
            net.clone(),
            mining::Config {
                miner_address: Some(miner.parse().expect("the hard-coded address is valid")),
                ..Default::default()
            },
            false,
            "0.0.1",
            "RPC test",
            mempool,
            state,
            read_state.clone(),
            verifier,
            MockSyncStatus::default(),
            tip,
            MockAddressBookPeers::default(),
            rx,
            Some(submit_block_channel.sender()),
        );

        // The blocks before NU8 pay a transparent address, which needs no proof.
        let transparent = Address::from(TransparentAddress::PublicKeyHash([7; 20]))
            .to_zcash_address(&net)
            .to_string();
        let hashes = rpc.generate_to_address(NU8 - 1, transparent.clone()).await;
        assert_eq!(hashes.map(|hashes| hashes.len()), Ok(71));

        // The first two blocks from NU8 pay the configured miner.
        for height in [NU8, NU8 + 1] {
            let GetBlockTemplateResponse::TemplateMode(template) = rpc
                .get_block_template(None)
                .await
                .expect("a block template is built at each height")
            else {
                panic!("a request without parameters returns a block template");
            };
            let block = proposal_block_from_template(&template, None, &net).unwrap();
            let coinbase = &block.transactions[0];
            assert_eq!(block.coinbase_height(), Some(Height(height)));
            assert_eq!(coinbase.version(), 7, "{height}");
            assert!(coinbase.has_ironwood_shielded_data(), "{height}");
            assert!(coinbase.outputs().is_empty(), "{height}");
            let bundle = coinbase
                .coinbase_bundle()
                .expect("a V7 coinbase has a coinbase bundle");
            assert_eq!(u64::from(bundle.block_subsidy()), 0, "{height}");
            assert!(bundle.lockbox_deposits().is_empty(), "{height}");

            let data = HexData(block.zcash_serialize_to_vec().unwrap());
            let proposal = rpc
                .get_block_template(Some(GetBlockTemplateParameters {
                    mode: GetBlockTemplateRequestMode::Proposal,
                    data: Some(data.clone()),
                    ..Default::default()
                }))
                .await;
            assert_eq!(
                proposal,
                Ok(GetBlockTemplateResponse::ProposalMode(
                    BlockProposalResponse::Valid
                )),
                "{height}"
            );
            let response = rpc.submit_block(data, None).await;
            assert_eq!(response, Ok(SubmitBlockResponse::Accepted), "{height}");
        }

        // The next block pays the transparent address one output without value.
        let hashes = rpc.generate_to_address(1, transparent).await;
        let [hash] = hashes.expect("`generatetoaddress` mines a block")[..] else {
            panic!("`generatetoaddress` mines one block");
        };
        let request = ReadRequest::Block(hash.hash().into());
        let ReadResponse::Block(Some(block)) = read_state.oneshot(request).await.unwrap() else {
            panic!("the state has the block that was mined");
        };
        let coinbase = &block.transactions[0];
        assert_eq!(block.coinbase_height(), Some(Height(NU8 + 2)));
        assert_eq!(coinbase.version(), 7);
        assert!(!coinbase.has_ironwood_shielded_data());
        let outputs = coinbase.outputs();
        let values: Vec<_> = outputs
            .iter()
            .map(|output| output.value().zatoshis())
            .collect();
        assert_eq!(values, [0]);
    }
}

/// On a Regtest chain, a V7 transaction ([ZIP 248]) that spends a Sapling note is refused by the
/// mempool transaction verifier before NU8, and accepted from NU8. The next block template then
/// has it, and the block is accepted and committed: the state has the transaction and its
/// nullifier.
///
/// The transaction spends the note that the coinbase transaction of block 1 pays, at that
/// block's Sapling anchor. `zcash_primitives` builds, proves and signs it. Both verifiers and
/// the state are the real ones. The mempool is a stand-in that offers the transaction which the
/// verifier accepted: zebrad's Regtest tests cover the real mempool.
///
/// [ZIP 248]: https://zips.z.cash/zip-0248
#[tokio::test(flavor = "multi_thread")]
async fn regtest_v7_transaction_is_refused_before_nu8_and_mined_from_nu8() {
    use std::convert::Infallible;

    use rand::{rand_core::UnwrapErr, rngs::SysRng};
    use sapling_crypto::{
        keys::PreparedIncomingViewingKey,
        note_encryption::{try_sapling_note_decryption, Zip212Enforcement},
        zip32::ExtendedSpendingKey,
        CommitmentTree, IncrementalWitness, Node,
    };
    use zcash_keys::address::UnifiedAddress;
    use zcash_primitives::transaction::{
        builder::{BuildConfig, Builder, BundlePadding},
        fees::fixed::FeeRule,
        TxVersion,
    };
    use zcash_protocol::value::Zatoshis;
    use zebra_chain::block::genesis::regtest_genesis_block;
    use zebra_consensus::{error::TransactionError, transaction::MempoolRequest};

    /// The NU8 activation height.
    const NU8: u32 = 3;

    /// The fee of the V7 transaction, in zatoshis.
    const FEE: u64 = 10_000;

    /// Mines the next block template of `rpc`, and returns its block.
    async fn mine(rpc: &impl RpcServer, net: &Network) -> Block {
        let GetBlockTemplateResponse::TemplateMode(template) = rpc
            .get_block_template(None)
            .await
            .expect("a block template is built at each height")
        else {
            panic!("a request without parameters returns a block template");
        };
        let block = proposal_block_from_template(&template, None, net).unwrap();
        let data = HexData(block.zcash_serialize_to_vec().unwrap());
        let response = rpc.submit_block(data, None).await;
        assert_eq!(response, Ok(SubmitBlockResponse::Accepted));

        block
    }

    let _init_guard = zebra_test::init();

    let net = Network::new_regtest(
        testnet::ConfiguredActivationHeights {
            nu7: Some(1),
            nu8: Some(NU8),
            ..Default::default()
        }
        .into(),
    );

    // Without an Orchard receiver, the coinbase pays the Sapling receiver.
    let key = ExtendedSpendingKey::master(&[]).expect("the empty seed gives a valid key");
    let viewing_key = key.to_diversifiable_full_viewing_key();
    let (_, sapling) = viewing_key.default_address();
    let transparent = TransparentAddress::PublicKeyHash([7; 20]);
    let miner = UnifiedAddress::from_receivers(None, Some(sapling), Some(transparent), None, None)
        .expect("a unified address is valid with only Sapling and transparent receivers");

    let (state, read_state, tip, _) =
        zebra_state::populated_state([regtest_genesis_block()], &net).await;
    let (block_verifier, transaction_verifier, _, _) =
        zebra_consensus::router::init_test(Default::default(), &net, state.clone()).await;

    // The mempool stand-in: the transactions that it offers for block templates, and the chain
    // tip that they are verified on. A template only takes them when that is its own tip.
    let (mempool_sender, mempool_receiver) =
        tokio::sync::watch::channel((Vec::<VerifiedUnminedTx>::new(), Hash([0; 32])));
    let mempool = tower::service_fn(move |_request| {
        let (transactions, last_seen_tip_hash) = mempool_receiver.borrow().clone();

        async move {
            Ok::<_, BoxError>(mempool::Response::FullTransactions {
                transactions,
                transaction_dependencies: Default::default(),
                last_seen_tip_hash,
            })
        }
    });
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let submit_block_channel = crate::SubmitBlockChannel::new();
    let (rpc, _) = RpcImpl::new(
        net.clone(),
        mining::Config {
            miner_address: Some(Address::from(miner).to_zcash_address(&net)),
            ..Default::default()
        },
        false,
        "0.0.1",
        "RPC test",
        mempool,
        state,
        read_state.clone(),
        block_verifier,
        MockSyncStatus::default(),
        tip,
        MockAddressBookPeers::default(),
        rx,
        Some(submit_block_channel.sender()),
    );

    // The coinbase transaction of block 1 pays one Sapling note to the key. It is the only note
    // in the Sapling note commitment tree, so its path and the tree's root are known.
    let block_1 = mine(&rpc, &net).await;
    let bundle = block_1.transactions[0].sapling_bundle();
    let [output] = bundle
        .expect("the coinbase pays the key")
        .shielded_outputs()
    else {
        panic!("the coinbase has one Sapling output");
    };
    let incoming_viewing_key = PreparedIncomingViewingKey::new(&viewing_key.fvk().vk.ivk());
    let (note, _, _) =
        try_sapling_note_decryption(&incoming_viewing_key, output, Zip212Enforcement::On)
            .expect("the key decrypts the note that pays it");
    let mut tree = CommitmentTree::empty();
    tree.append(Node::from_cmu(output.cmu()))
        .expect("the tree has room for a note");
    let witness = IncrementalWitness::from_tree(tree).expect("the tree has a note");

    // The transaction pays the note's value, less the fee, to a transparent address.
    let mut builder = Builder::new(
        &net,
        NU8.into(),
        BuildConfig::Standard {
            sapling_anchor: Some(witness.root().into()),
            orchard_anchor: None,
            ironwood_anchor: None,
            orchard_padding: BundlePadding::DEFAULT,
            ironwood_padding: BundlePadding::DEFAULT,
        },
    );
    builder
        .propose_version::<Infallible>(TxVersion::V7)
        .expect("V7 is a valid version from NU8");
    builder
        .add_sapling_spend::<Infallible>(
            viewing_key.fvk().clone(),
            note.clone(),
            witness.path().expect("the witness has the note's path"),
        )
        .expect("the note is in the tree of the anchor");
    builder
        .add_transparent_output(
            &transparent,
            Zatoshis::from_u64(note.value().inner() - FEE).unwrap(),
        )
        .unwrap();
    let prover = zebra_consensus::sapling_prover();
    let built = builder
        .build(
            &Default::default(),
            &NoPqKeys,
            &[key],
            Default::default(),
            UnwrapErr(SysRng),
            prover,
            prover,
            &FeeRule::non_standard(Zatoshis::from_u64(FEE).unwrap()),
        )
        .expect("the library builds a V7 transaction that spends the note");
    let mut data = vec![];
    built.transaction().write(&mut data).unwrap();
    let v7: Arc<Transaction> = data.zcash_deserialize_into().unwrap();
    assert_eq!(v7.version(), 7);
    assert_eq!(v7.network_upgrade(), Some(NetworkUpgrade::Nu8));
    assert_eq!(v7.sapling_spends().count(), 1);

    let verify = |height| {
        transaction_verifier.clone().oneshot(MempoolRequest {
            transaction: v7.clone().into(),
            height: Height(height),
        })
    };

    // Before NU8, the transaction is refused for its NU8 branch ID.
    let error = verify(NU8 - 1)
        .await
        .expect_err("a V7 transaction is invalid before NU8");
    assert_eq!(
        error.downcast_ref::<TransactionError>(),
        Some(&TransactionError::WrongConsensusBranchId),
        "{error:?}"
    );
    let block_2 = mine(&rpc, &net).await;
    assert_eq!(block_2.coinbase_height(), Some(Height(NU8 - 1)));
    assert_eq!(block_2.transactions.len(), 1);

    // From NU8, the same transaction is accepted: the state has its anchor, and not its
    // nullifier. The mempool stand-in then offers it on the chain tip.
    let verified = verify(NU8)
        .await
        .expect("a V7 transaction is valid from NU8")
        .transaction;
    assert_eq!(u64::from(verified.miner_fee), FEE);
    mempool_sender
        .send((vec![verified], block_2.hash()))
        .expect("the mempool stand-in has a receiver");

    let block_3 = mine(&rpc, &net).await;
    assert_eq!(block_3.coinbase_height(), Some(Height(NU8)));
    let transactions: Vec<_> = block_3.transactions[1..]
        .iter()
        .map(|tx| tx.hash())
        .collect();
    assert_eq!(transactions, [v7.hash()]);
    // The V7 coinbase states the fee before the part that ZIP 235 removes from circulation.
    let deltas = block_3.transactions[0].value_pool_deltas();
    let fees = deltas.value_delta(zcash_primitives::transaction::zip248::BundleType::FEE);
    assert_eq!(fees.map(i64::from), i64::try_from(FEE).ok());

    let response = read_state
        .clone()
        .oneshot(ReadRequest::Transaction(v7.hash()))
        .await
        .unwrap();
    let ReadResponse::Transaction(Some(mined)) = response else {
        panic!("the state has the transaction: {response:?}");
    };
    assert_eq!(mined.height, Height(NU8));
    assert_eq!(
        mined.tx.zcash_serialize_to_vec().unwrap(),
        v7.zcash_serialize_to_vec().unwrap()
    );

    // `getrawtransaction` and `getblock` report both V7 transactions of the block.
    let coinbase = &block_3.transactions[0];
    let block = serde_json::to_value(rpc.get_block(NU8.to_string(), Some(3)).await.unwrap());
    let block = block.unwrap();
    assert_eq!(block["height"], NU8);
    for (tx, json) in [coinbase, &v7]
        .into_iter()
        .zip(block["tx"].as_array().unwrap())
    {
        let block_hash = Some(block_3.hash().to_string());
        let raw = rpc.get_raw_transaction(tx.hash().encode_hex(), Some(1), block_hash);
        let raw = serde_json::to_value(raw.await.unwrap()).unwrap();
        for field in ["txid", "valuePoolDeltas", "coinbase", "vin", "size"] {
            assert_eq!(raw[field], json[field], "{field}");
        }
        assert!(raw["valuePoolDeltas"].is_array());
        assert_eq!(raw["vin"], serde_json::json!([]));
    }
    assert_eq!(block["tx"][0]["coinbase"]["blockHeight"], NU8);
    assert!(block["tx"][1].get("coinbase").is_none());
    assert_eq!(block["tx"][1]["fee"], 0.0001);

    // The verifier now refuses the transaction: the state has its nullifier.
    let error = verify(NU8 + 1)
        .await
        .expect_err("a transaction that spends a spent note is invalid");
    let error = format!("{error:?}");
    assert!(error.contains("DuplicateSaplingNullifier"), "{error}");
}

/// The default chain-info response reports every issued pool with zero balance.
#[test]
fn default_chain_info_reports_zero_pools() {
    let _test_guard = zebra_test::init();

    let response = serde_json::to_value(GetBlockchainInfoResponse::default()).unwrap();
    let pools = response["valuePools"].as_array().unwrap();

    let ids = pools
        .iter()
        .map(|pool| pool["id"].as_str().unwrap())
        .collect::<Vec<_>>();

    assert_eq!(
        ids,
        [
            "transparent",
            "sprout",
            "sapling",
            "orchard",
            "lockbox",
            "ironwood",
            "fdldf"
        ]
    );

    for pool in pools {
        assert_eq!(pool["chainValueZat"], 0);
        assert_eq!(pool["chainValue"].as_f64(), Some(0.0));
        assert_eq!(pool["monitored"], false);
    }
}

#[tokio::test]
async fn send_raw_transaction_rejects_trailing_bytes() {
    let _init_guard = zebra_test::init();

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state, 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    let v5_block: Block = zebra_test::vectors::BLOCK_MAINNET_1687106_BYTES
        .zcash_deserialize_into()
        .expect("NU5 block vector should deserialize");
    let v5_tx = v5_block
        .transactions
        .iter()
        .find(|tx| tx.version() == 5)
        .expect("NU5 block vector should contain a V5 transaction")
        .clone();
    let v5_bytes = v5_tx
        .zcash_serialize_to_vec()
        .expect("V5 transaction should serialize");

    // ZIP 248 `transparent_1in_1out` test vector.
    let v7_bytes: &[u8] = &[
        0x07, 0x00, 0x00, 0x80, 0x20, 0xa3, 0x87, 0x87, 0x92, 0x30, 0xe1, 0x42, 0x8d, 0x61, 0x99,
        0x05, 0x02, 0x00, 0x00, 0x10, 0x27, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x00, 0xf0,
        0xd8, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01, 0x00, 0x00, 0x40, 0x01, 0x5b, 0x0c, 0xe1,
        0x52, 0xa8, 0x04, 0x9e, 0x29, 0x4c, 0x4d, 0x6e, 0x66, 0xb1, 0x64, 0x93, 0x9d, 0xaf, 0xfa,
        0x2e, 0xf6, 0xee, 0x69, 0x21, 0x48, 0x1c, 0xdd, 0x86, 0xb3, 0xcc, 0x43, 0x18, 0xd9, 0x61,
        0x4f, 0xc8, 0x20, 0x90, 0x5d, 0x04, 0x2b, 0x01, 0x5d, 0x1a, 0x24, 0x18, 0x51, 0x58, 0x00,
        0x00, 0x07, 0x52, 0x51, 0x00, 0x6a, 0x53, 0x53, 0x52, 0x00, 0x00, 0x01, 0xcf, 0xb1, 0xcd,
        0x01, 0x00, 0x00, 0x04, 0x01, 0x00, 0x01, 0x6a,
    ];
    let v7_tx: Arc<Transaction> = v7_bytes
        .zcash_deserialize_into()
        .expect("V7 transaction vector should deserialize");
    assert_eq!(v7_tx.version(), 7);

    for (tx, tx_bytes) in [(v5_tx, v5_bytes.as_slice()), (v7_tx, v7_bytes)] {
        let with_trailing = format!("{}00", hex::encode(tx_bytes));
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            rpc.send_raw_transaction(with_trailing, None),
        )
        .await
        .expect("trailing-byte rejection must not stall waiting on the mempool")
        .expect_err("trailing bytes after transaction must be rejected");

        assert_eq!(error.code(), ErrorCode::ServerError(-22).code());
        assert_eq!(
            error.message(),
            "parse error: trailing bytes after transaction"
        );

        mempool.expect_no_requests().await;
        state.expect_no_requests().await;

        let rpc_clone = rpc.clone();
        let exact_hex = hex::encode(tx_bytes);
        let send_task =
            tokio::spawn(async move { rpc_clone.send_raw_transaction(exact_hex, None).await });

        let expected_request = mempool::Request::Queue(vec![UnminedTx::from(tx.clone()).into()]);
        let (rsp_tx, rsp_rx) = tokio::sync::oneshot::channel();
        let _ = rsp_tx.send(Ok(()));
        mempool
            .expect_request(expected_request)
            .await
            .respond(mempool::Response::Queued(vec![Ok(rsp_rx)]));

        state.expect_no_requests().await;

        let result = send_task
            .await
            .expect("send_raw_transaction task should not panic");
        assert_eq!(result, Ok(SendRawTransactionResponse(tx.hash())));
    }

    assert!(rpc_tx_queue.now_or_never().is_none());
}
