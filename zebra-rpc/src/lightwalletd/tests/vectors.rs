//! Fixed test vectors for the lightwalletd gRPC server.

use std::{collections::HashSet, sync::Arc, time::Duration};

use futures::StreamExt;
use tokio::{sync::broadcast, task::JoinHandle};
use tower::{buffer::Buffer, BoxError};

use zebra_chain::{
    block::Block,
    chain_sync_status::MockSyncStatus,
    chain_tip::{
        mock::{MockChainTip, MockChainTipSender},
        NoChainTip,
    },
    parameters::Network::Mainnet,
    serialization::{ZcashDeserializeInto, ZcashSerialize},
};
use zebra_network::address_book_peers::MockAddressBookPeers;
use zebra_node_services::mempool::{self, MempoolChange, MempoolTxSubscriber};
use zebra_state::{ReadRequest, ReadResponse};
use zebra_test::{
    mock_service::{MockService, PanicAssertion},
    prelude::color_eyre::{eyre::eyre, Result},
};

use crate::{
    lightwalletd::{
        self, compact_tx_streamer_client::CompactTxStreamerClient, BlockId, CompactTx, Empty,
    },
    methods::RpcImpl,
};

/// The mocked read state service the server is built on.
type MockReadState = MockService<ReadRequest, ReadResponse, PanicAssertion, BoxError>;

/// The mocked mempool service the server is built on.
type MockMempool = MockService<mempool::Request, mempool::Response, PanicAssertion, BoxError>;

/// A missing note commitment tree must not be served as an empty tree.
///
/// The block read can succeed while a tree read fails, for example when a reorg
/// lands between them. Reporting a tree size of zero would tell a light client
/// that no notes exist as of that block, corrupting every note position it
/// derives from it, so the request must fail instead.
#[tokio::test]
async fn get_block_errors_when_a_commitment_tree_is_missing() -> Result<()> {
    let _init_guard = zebra_test::init();

    let (_server_task, mut client, mut read_state, _mempool, _chain_tip_sender, _mempool_change) =
        start_server_and_get_client().await?;

    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES.zcash_deserialize_into()?;
    let height = block
        .coinbase_height()
        .expect("test block has a coinbase height");

    let request_task = tokio::spawn(async move {
        client
            .get_block(tonic::Request::new(BlockId {
                height: height.0.into(),
                hash: Vec::new(),
            }))
            .await
    });

    read_state
        .expect_request_that(|request| matches!(request, ReadRequest::Block(_)))
        .await
        .respond(ReadResponse::Block(Some(block)));

    // The trees are read concurrently, so answer whichever arrives first. Both are
    // missing here. This block is pre-NU6.3, so no Ironwood read is issued.
    for _ in 0..2 {
        let handler = read_state
            .expect_request_that(|request| {
                matches!(
                    request,
                    ReadRequest::SaplingTree(_) | ReadRequest::OrchardTree(_)
                )
            })
            .await;

        let response = match handler.request() {
            ReadRequest::SaplingTree(_) => ReadResponse::SaplingTree(None),
            _ => ReadResponse::OrchardTree(None),
        };

        handler.respond(response);
    }

    let status = request_task
        .await
        .expect("request task should not panic")
        .expect_err("a missing commitment tree must not be served as a zero tree size");

    assert_ne!(status.code(), tonic::Code::Ok);

    Ok(())
}

/// A `nullifiers_only` response must not read the note commitment trees.
///
/// lightwalletd's `pruneCompactBlockToNullifiers` zeroes the tree sizes, so reading
/// them costs two state reads per block on the bulk-scan path for a value the client
/// discards, and lets a reorg between the reads abort the whole stream.
#[tokio::test]
async fn get_block_nullifiers_does_not_read_the_commitment_trees() -> Result<()> {
    let _init_guard = zebra_test::init();

    let (_server_task, mut client, mut read_state, _mempool, _chain_tip_sender, _mempool_change) =
        start_server_and_get_client().await?;

    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES.zcash_deserialize_into()?;
    let height = block
        .coinbase_height()
        .expect("test block has a coinbase height");

    let request_task = tokio::spawn(async move {
        client
            .get_block_nullifiers(tonic::Request::new(BlockId {
                height: height.0.into(),
                hash: Vec::new(),
            }))
            .await
    });

    read_state
        .expect_request_that(|request| matches!(request, ReadRequest::Block(_)))
        .await
        .respond(ReadResponse::Block(Some(block)));

    // Only the block was answered: if the trees were still read, this would hang.
    let compact_block = request_task
        .await
        .expect("request task should not panic")
        .expect("the block should be served without reading the trees")
        .into_inner();

    let chain_metadata = compact_block
        .chain_metadata
        .expect("compact blocks always carry chain metadata");

    assert_eq!(chain_metadata.sapling_commitment_tree_size, 0);
    assert_eq!(chain_metadata.orchard_commitment_tree_size, 0);
    assert_eq!(chain_metadata.ironwood_commitment_tree_size, 0);

    Ok(())
}

/// Before NU6.3 there is no Ironwood tree, so the Ironwood read is skipped entirely.
///
/// The Sapling and Orchard trees are missing-is-an-error, because a zero size would
/// corrupt the note positions a client derives. Ironwood is different only before its
/// activation height: zero is then the true size, so a pre-NU6.3 block must be served
/// with a zero Ironwood size without issuing the third state read at all.
#[tokio::test]
async fn get_block_serves_pre_nu6_3_blocks_without_an_ironwood_tree() -> Result<()> {
    let _init_guard = zebra_test::init();

    let (_server_task, mut client, mut read_state, _mempool, _chain_tip_sender, _mempool_change) =
        start_server_and_get_client().await?;

    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES.zcash_deserialize_into()?;
    let height = block
        .coinbase_height()
        .expect("test block has a coinbase height");

    let request_task = tokio::spawn(async move {
        client
            .get_block(tonic::Request::new(BlockId {
                height: height.0.into(),
                hash: Vec::new(),
            }))
            .await
    });

    read_state
        .expect_request_that(|request| matches!(request, ReadRequest::Block(_)))
        .await
        .respond(ReadResponse::Block(Some(block)));

    // Sapling and Orchard have trees at this height; Ironwood does not exist yet, so
    // only two reads arrive. If an Ironwood read were still issued, this would hang.
    for _ in 0..2 {
        let handler = read_state
            .expect_request_that(|request| {
                matches!(
                    request,
                    ReadRequest::SaplingTree(_) | ReadRequest::OrchardTree(_)
                )
            })
            .await;

        let response = match handler.request() {
            ReadRequest::SaplingTree(_) => {
                ReadResponse::SaplingTree(Some(Arc::new(Default::default())))
            }
            _ => ReadResponse::OrchardTree(Some(Arc::new(Default::default()))),
        };

        handler.respond(response);
    }

    let compact_block = request_task
        .await
        .expect("request task should not panic")
        .expect("a pre-NU6.3 block must be served without an Ironwood tree")
        .into_inner();

    let chain_metadata = compact_block
        .chain_metadata
        .expect("compact blocks always carry chain metadata");

    assert_eq!(chain_metadata.ironwood_commitment_tree_size, 0);

    Ok(())
}

/// Ironwood actions must be served in their own field, not merged into `actions`.
///
/// Ironwood reuses the Orchard action encoding, so the two are structurally identical
/// and easy to conflate. They commit to separate note commitment trees, so a client
/// that received them in one list would derive Ironwood note positions from the Orchard
/// tree.
#[test]
fn compact_tx_keeps_ironwood_actions_separate_from_orchard() {
    use zebra_chain::{
        parameters::NetworkUpgrade,
        transaction::arbitrary::{fake_bundle_for_branch, fake_v6_transaction},
    };

    let _init_guard = zebra_test::init();

    let orchard = fake_bundle_for_branch(
        zcash_protocol::consensus::BranchId::Nu6_3,
        orchard::ValuePool::Orchard,
        1,
        1,
    )
    .expect("the Orchard pool is defined at NU6.3");
    let ironwood = fake_bundle_for_branch(
        zcash_protocol::consensus::BranchId::Nu6_3,
        orchard::ValuePool::Ironwood,
        2,
        2,
    )
    .expect("the Ironwood pool is defined at NU6.3");

    let tx = fake_v6_transaction(NetworkUpgrade::Nu6_3, Some(orchard), Some(ironwood));
    let compact_tx = CompactTx::from_transaction(0, tx.hash(), &tx, false);

    assert_eq!(
        compact_tx.actions.len(),
        1,
        "the Orchard bundle's actions belong in `actions`",
    );
    assert_eq!(
        compact_tx.ironwood_actions.len(),
        2,
        "the Ironwood bundle's actions belong in `ironwood_actions`",
    );

    // A nullifiers-only tx carries nullifiers for both pools, and nothing else.
    let nullifiers_only = CompactTx::from_transaction(0, tx.hash(), &tx, true);

    assert_eq!(nullifiers_only.ironwood_actions.len(), 2);
    assert!(nullifiers_only
        .ironwood_actions
        .iter()
        .all(|action| !action.nullifier.is_empty() && action.cmx.is_empty()));
}

/// A transaction whose only shielded data is an Ironwood bundle belongs in a compact block.
#[test]
fn ironwood_only_transactions_have_compact_data() {
    use zebra_chain::{
        parameters::NetworkUpgrade,
        transaction::arbitrary::{fake_bundle_for_branch, fake_v6_transaction},
    };

    let _init_guard = zebra_test::init();

    let ironwood = fake_bundle_for_branch(
        zcash_protocol::consensus::BranchId::Nu6_3,
        orchard::ValuePool::Ironwood,
        1,
        1,
    )
    .expect("the Ironwood pool is defined at NU6.3");

    let tx = fake_v6_transaction(NetworkUpgrade::Nu6_3, None, Some(ironwood));

    assert!(
        lightwalletd::has_compact_data(&tx),
        "an Ironwood-only transaction must not be filtered out of a compact block",
    );
    assert!(
        lightwalletd::has_nullifiers(&tx),
        "an Ironwood-only transaction must not be filtered out of a nullifiers-only block",
    );
}

/// A raw transaction larger than a block must be rejected before it is hex-encoded.
///
/// Hex-encoding doubles a client-controlled buffer, and a transaction that big can
/// never be mined.
#[tokio::test]
async fn send_transaction_rejects_oversized_raw_transactions() -> Result<()> {
    let _init_guard = zebra_test::init();

    let (_server_task, mut client, _read_state, _mempool, _chain_tip_sender, _mempool_change) =
        start_server_and_get_client().await?;

    let oversized = vec![0; zebra_chain::block::MAX_BLOCK_BYTES as usize + 1];

    let status = client
        .send_transaction(tonic::Request::new(lightwalletd::RawTransaction {
            data: oversized,
            height: 0,
        }))
        .await
        .expect_err("an oversized transaction must be rejected");

    assert_eq!(status.code(), tonic::Code::InvalidArgument);

    Ok(())
}

#[tokio::test]
async fn send_transaction_rejects_trailing_bytes() -> Result<()> {
    let _init_guard = zebra_test::init();

    let (_server_task, mut client, _read_state, mut mempool, _chain_tip_sender, _mempool_change) =
        start_server_and_get_client().await?;

    let v5_block: Block = zebra_test::vectors::BLOCK_MAINNET_1687106_BYTES
        .zcash_deserialize_into()
        .expect("NU5 block vector should deserialize");
    let mut data = v5_block
        .transactions
        .iter()
        .find(|tx| tx.version() == 5)
        .expect("NU5 block vector should contain a V5 transaction")
        .zcash_serialize_to_vec()
        .expect("V5 transaction should serialize");
    data.push(0x00);

    let response = client
        .send_transaction(tonic::Request::new(lightwalletd::RawTransaction {
            data,
            height: 0,
        }))
        .await?
        .into_inner();

    assert_eq!(response.error_code, -22);
    assert_eq!(
        response.error_message,
        "parse error: trailing bytes after transaction"
    );

    mempool.expect_no_requests().await;

    Ok(())
}

/// A lagged mempool change subscription must not silently drop transactions.
///
/// The change channel is bounded, so a stream that falls behind loses changes and the
/// transactions they carried. Skipping them would leave the client short with no way to
/// notice, so the mempool is re-read instead.
#[tokio::test]
async fn mempool_stream_re_reads_the_mempool_after_lagging() -> Result<()> {
    let _init_guard = zebra_test::init();

    let (_server_task, mut client, _read_state, mut mempool, _chain_tip_sender, mempool_change) =
        start_server_and_get_client().await?;

    // Hold the stream open for the whole test, so the server keeps serving it.
    let _stream_task = tokio::spawn(async move {
        let response = client
            .get_mempool_stream(tonic::Request::new(Empty {}))
            .await
            .expect("the mempool stream should open");

        let mut stream = response.into_inner();
        while stream.next().await.is_some() {}
    });

    // Hold the initial snapshot open, so the change subscription falls behind while the
    // server is busy with it.
    let initial_read = mempool
        .expect_request_that(|request| matches!(request, mempool::Request::FullTransactions))
        .await;

    // The change channel holds one message, so this leaves the subscription lagging.
    for _ in 0..3 {
        let _ = mempool_change.send(MempoolChange::added(HashSet::new()));
    }

    initial_read.respond(empty_mempool_response());

    // Lagging must trigger a second read of the mempool rather than being skipped.
    mempool
        .expect_request_that(|request| matches!(request, mempool::Request::FullTransactions))
        .await
        .respond(empty_mempool_response());

    Ok(())
}

/// Returns a mempool response with no transactions in it.
fn empty_mempool_response() -> mempool::Response {
    mempool::Response::FullTransactions {
        transactions: Vec::new(),
        transaction_dependencies: Default::default(),
        last_seen_tip_hash: zebra_chain::block::Hash([0; 32]),
    }
}

/// Starts the lightwalletd gRPC server against mocked services, and connects a client to it.
async fn start_server_and_get_client() -> Result<(
    JoinHandle<Result<(), BoxError>>,
    CompactTxStreamerClient<tonic::transport::Channel>,
    MockReadState,
    MockMempool,
    MockChainTipSender,
    broadcast::Sender<MempoolChange>,
)> {
    let listen_addr = "127.0.0.1:0"
        .parse()
        .expect("hard-coded IP and port should parse");

    let read_state: MockReadState = MockService::build()
        .with_max_request_delay(Duration::from_secs(2))
        .for_unit_tests();
    let mempool: MockMempool = MockService::build()
        .with_max_request_delay(Duration::from_secs(2))
        .for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();

    let (chain_tip, chain_tip_sender) = MockChainTip::new();
    let (mempool_change_sender, _) = broadcast::channel(1);

    let (_misbehavior_tx, misbehavior_rx) = tokio::sync::watch::channel(None);
    let (rpc, _rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "lightwalletd test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state, 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        misbehavior_rx,
        None,
    );

    let (server_task, listen_addr) = lightwalletd::server::init(
        listen_addr,
        rpc,
        read_state.clone(),
        Buffer::new(mempool.clone(), 1),
        chain_tip,
        MempoolTxSubscriber::new(mempool_change_sender.clone()),
        Mainnet,
    )
    .await
    .map_err(|error| eyre!(error))?;

    // Retry the connection instead of sleeping for a fixed time, so the test does
    // not depend on how long the server takes to start accepting.
    let endpoint = tonic::transport::channel::Endpoint::new(format!("http://{listen_addr}"))
        .expect("endpoint built from a bound address should parse")
        .timeout(Duration::from_secs(2));

    let mut client = None;
    for _ in 0..50 {
        if let Ok(connected) = CompactTxStreamerClient::connect(endpoint.clone()).await {
            client = Some(connected);
            break;
        }

        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let client = client.ok_or_else(|| eyre!("could not connect to the lightwalletd server"))?;

    Ok((
        server_task,
        client,
        read_state,
        mempool,
        chain_tip_sender,
        mempool_change_sender,
    ))
}

/// Permanently rejected ~1.8 MB V7 PQ transactions submitted through lightwalletd
/// `SendTransaction` must not be kept in the background RPC retry queue across blocks.
#[tokio::test(start_paused = true)]
async fn send_transaction_does_not_retry_permanent_v7_pq_rejection() {
    use tokio::sync::oneshot;
    use zebra_chain::{
        block::Height,
        serialization::ZcashSerialize,
        transaction::{self, LockTime, Transaction, UnminedTx},
        transparent::{
            self, OutPoint, PqFormat, PqInput, PqLock, PqOutput, PqScheme, PQ_COMMITMENT_LEN,
        },
    };
    use zebra_consensus::error::TransactionError;

    use crate::lightwalletd::{
        compact_tx_streamer_server::CompactTxStreamer, server::LightwalletdRPC, RawTransaction,
    };

    let _init_guard = zebra_test::init();

    let mut mempool: MockMempool = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut read_state: MockReadState = MockService::build().for_unit_tests();

    let (chain_tip, chain_tip_sender) = MockChainTip::new();
    chain_tip_sender.send_best_tip_height(Height(1));
    let (mempool_change_sender, _) = broadcast::channel(1);
    let (_misbehavior_tx, misbehavior_rx) = tokio::sync::watch::channel(None);

    let (rpc, _rpc_tx_queue) = RpcImpl::new(
        Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "lightwalletd test",
        Buffer::new(mempool.clone(), 5),
        Buffer::new(state, 1),
        Buffer::new(read_state.clone(), 5),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        chain_tip.clone(),
        MockAddressBookPeers::default(),
        misbehavior_rx,
        None,
    );

    let service = LightwalletdRPC {
        rpc: rpc.clone(),
        read_state: Buffer::new(read_state.clone(), 5),
        mempool: Buffer::new(mempool.clone(), 5),
        latest_chain_tip: chain_tip,
        mempool_change: MempoolTxSubscriber::new(mempool_change_sender),
        network: Mainnet,
    };

    let pq_tx = Arc::new(Transaction::test_v7(
        vec![],
        vec![],
        vec![PqInput {
            outpoint: OutPoint {
                hash: transaction::Hash([0x44; 32]),
                index: 0,
            },
            sequence: u32::MAX,
            unlock_script: transparent::Script::new(&vec![0x51; 1_800_000]),
        }],
        vec![PqOutput {
            value: 50_000.try_into().expect("valid amount"),
            lock: PqLock {
                format: PqFormat::ZERO,
                scheme: PqScheme::BONSAI,
                commitment: [0xbb; PQ_COMMITMENT_LEN],
            },
        }],
        LockTime::unlocked(),
        Height(1_000),
    ));
    let raw_bytes = pq_tx
        .zcash_serialize_to_vec()
        .expect("v7 transaction serializes");
    assert!(raw_bytes.len() > 1_800_000);

    let send_task = tokio::spawn(async move {
        service
            .send_transaction(tonic::Request::new(RawTransaction {
                data: raw_bytes,
                height: 0,
            }))
            .await
    });

    let (rsp_tx, rsp_rx) = oneshot::channel();
    let _ = rsp_tx.send(Err(
        Box::new(TransactionError::NonStandardInputs) as BoxError
    ));
    mempool
        .expect_request(mempool::Request::Queue(vec![UnminedTx::from(pq_tx).into()]))
        .await
        .respond(mempool::Response::Queued(vec![Ok(rsp_rx)]));

    let response = send_task
        .await
        .expect("task completes")
        .expect("gRPC returns SendResponse")
        .into_inner();
    assert_eq!(response.error_code, -25);

    for height in 2..=6 {
        chain_tip_sender.send_best_tip_height(Height(height));
        tokio::time::advance(Duration::from_secs(160)).await;
        tokio::task::yield_now().await;
    }

    mempool.expect_no_requests().await;
    read_state.expect_no_requests().await;
    drop(rpc);
}
