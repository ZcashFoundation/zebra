//! Fixed test vectors for indexer RPCs

use std::{collections::HashSet, sync::Arc, time::Duration};

use futures::StreamExt;
use tokio::{sync::broadcast, task::JoinHandle};
use tower::BoxError;
use zebra_chain::{
    block::{genesis::regtest_genesis_block, Block, Height, SerializedBlock},
    chain_tip::mock::{MockChainTip, MockChainTipSender},
    parameters::Network::Mainnet,
    serialization::{BytesInDisplayOrder, ZcashDeserializeInto, ZcashSerialize},
    transaction::{self, UnminedTxId},
};
use zebra_node_services::mempool::{MempoolChange, MempoolTxSubscriber};
use zebra_state::{HashOrHeight, NonFinalizedBlocksListener, ReadRequest, ReadResponse};
use zebra_test::{
    mock_service::{MockService, PanicAssertion},
    prelude::color_eyre::{eyre::eyre, Result},
};

use crate::indexer::{
    self, indexer_client::IndexerClient, BlockAndHash, BlockRequest, Empty,
    NonFinalizedStateChangeRequest,
};

#[tokio::test]
async fn rpc_server_spawn() -> Result<()> {
    let _init_guard = zebra_test::init();

    let (
        _server_task,
        client,
        mock_read_service,
        mock_chain_tip_sender,
        mempool_transaction_sender,
    ) = start_server_and_get_client().await?;

    test_chain_tip_change(client.clone(), mock_chain_tip_sender).await?;
    test_mempool_change(client.clone(), mempool_transaction_sender).await?;
    test_get_block(client.clone(), mock_read_service.clone()).await?;
    test_non_finalized_state_change(client.clone(), mock_read_service).await?;

    Ok(())
}

/// Tests that `NonFinalizedStateChange` streams every buffered block when the listener channel is
/// already full as the subscription starts.
///
/// A full listener buffer is ordinary backpressure: the state side fills it while sending the
/// initial dump of the non-finalized state, faster than the consumer can serialize blocks onto the
/// wire. Treating it as a dead consumer drops the subscription on connect, and the client then
/// re-subscribes into the same condition.
async fn test_non_finalized_state_change(
    client: IndexerClient<tonic::transport::Channel>,
    mut mock_read_service: MockService<ReadRequest, ReadResponse, PanicAssertion, BoxError>,
) -> Result<()> {
    let blocks: Vec<Arc<Block>> = [
        &zebra_test::vectors::BLOCK_MAINNET_1_BYTES[..],
        &zebra_test::vectors::BLOCK_MAINNET_2_BYTES[..],
        &zebra_test::vectors::BLOCK_MAINNET_3_BYTES[..],
        &zebra_test::vectors::BLOCK_MAINNET_4_BYTES[..],
    ]
    .into_iter()
    .map(|bytes| bytes.zcash_deserialize_into())
    .collect::<std::result::Result<_, _>>()?;

    // Fill the listener channel to capacity, like the state side does when the non-finalized state
    // has more blocks than the buffer has slots.
    let (sender, receiver) = tokio::sync::mpsc::channel(blocks.len());
    for block in &blocks {
        sender
            .try_send((block.hash(), block.clone()))
            .expect("channel has one slot per block");
    }
    assert_eq!(
        receiver.capacity(),
        0,
        "the listener buffer should be full before the subscription starts"
    );

    let mut request_client = client.clone();
    let request_task = tokio::spawn(async move {
        request_client
            .non_finalized_state_change(tonic::Request::new(NonFinalizedStateChangeRequest {
                chain_tip_hashes: Vec::new(),
            }))
            .await
    });

    mock_read_service
        .expect_request(ReadRequest::NonFinalizedBlocksListener {
            known_chain_tips: HashSet::new(),
        })
        .await
        .respond(ReadResponse::NonFinalizedBlocksListener(
            NonFinalizedBlocksListener(Arc::new(receiver)),
        ));

    let mut response = request_task
        .await?
        .expect("non_finalized_state_change should succeed")
        .into_inner();

    for block in &blocks {
        let message = tokio::time::timeout(Duration::from_secs(3), response.next())
            .await
            .expect("should receive a non-finalized block before timeout")
            .expect("response stream should not end while blocks are buffered")
            .expect("non-finalized state change response should not be an error message");

        let (_decoded_block, decoded_hash) = message.decode().expect("response should decode");
        assert_eq!(decoded_hash, block.hash());
    }

    // Keep the state side of the channel open until every block has been received, so the stream
    // can only end early because the subscription was dropped.
    drop(sender);

    Ok(())
}

/// Tests that the `GetBlock` method returns the requested block and rejects an empty request.
async fn test_get_block(
    mut client: IndexerClient<tonic::transport::Channel>,
    mut mock_read_service: MockService<ReadRequest, ReadResponse, PanicAssertion, BoxError>,
) -> Result<()> {
    // A request whose bytes are neither a 32-byte hash nor a 4-byte height is rejected without
    // touching the state.
    let status = client
        .get_block(tonic::Request::new(BlockRequest {
            hash_or_height: Vec::new(),
        }))
        .await
        .expect_err("a block request without a valid hash or height should be rejected");
    assert_eq!(status.code(), tonic::Code::InvalidArgument);

    // A height above the maximum valid block height is rejected without touching the state.
    let status = client
        .get_block(tonic::Request::new(BlockRequest {
            hash_or_height: u32::MAX.to_be_bytes().to_vec(),
        }))
        .await
        .expect_err("an out-of-range block height should be rejected");
    assert_eq!(status.code(), tonic::Code::InvalidArgument);

    // A block requested by height is returned along with its hash, byte-for-byte identical
    // to constructing `BlockAndHash::new` from the parsed block.
    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES.zcash_deserialize_into()?;
    let expected_hash = block.hash();
    assert_ne!(
        expected_hash.bytes_in_display_order(),
        expected_hash.0,
        "test vector hash must be non-palindromic to verify display-order encoding"
    );
    let expected_message = BlockAndHash::new(expected_hash, block.clone());
    let height = block
        .coinbase_height()
        .expect("test block has a coinbase height");

    let mut request_client = client.clone();
    let request_task = tokio::spawn(async move {
        request_client
            .get_block(tonic::Request::new(BlockRequest {
                hash_or_height: height.0.to_be_bytes().to_vec(),
            }))
            .await
    });

    mock_read_service
        .expect_request(ReadRequest::RawBlock(HashOrHeight::Height(height)))
        .await
        .respond(ReadResponse::RawBlock(Some(SerializedBlock::from(
            block.as_ref(),
        ))));

    let response = request_task
        .await?
        .expect("get_block should succeed")
        .into_inner();
    assert_eq!(response, expected_message);
    assert_eq!(
        response.data,
        zebra_test::vectors::BLOCK_MAINNET_1_BYTES.as_slice()
    );
    let (decoded_block, decoded_hash) = response.decode().expect("response should decode");
    assert_eq!(decoded_hash, expected_hash);
    assert_eq!(decoded_block.hash(), expected_hash);

    // A block requested by 32-byte display-order hash is also returned byte-identically.
    let mut request_client = client.clone();
    let request_task = tokio::spawn(async move {
        request_client
            .get_block(tonic::Request::new(BlockRequest {
                hash_or_height: expected_hash.bytes_in_display_order().to_vec(),
            }))
            .await
    });

    mock_read_service
        .expect_request(ReadRequest::RawBlock(HashOrHeight::Hash(expected_hash)))
        .await
        .respond(ReadResponse::RawBlock(Some(SerializedBlock::from(
            block.as_ref(),
        ))));

    let response = request_task
        .await?
        .expect("get_block by hash should succeed")
        .into_inner();
    assert_eq!(response, expected_message);

    // A missing block returns NotFound.
    let mut request_client = client.clone();
    let request_task = tokio::spawn(async move {
        request_client
            .get_block(tonic::Request::new(BlockRequest {
                hash_or_height: height.0.to_be_bytes().to_vec(),
            }))
            .await
    });
    mock_read_service
        .expect_request(ReadRequest::RawBlock(HashOrHeight::Height(height)))
        .await
        .respond(ReadResponse::RawBlock(None));
    let status = request_task.await?.expect_err("missing block should fail");
    assert_eq!(status.code(), tonic::Code::NotFound);

    // Corrupt or truncated stored header bytes return Internal instead of panicking.
    let mut request_client = client.clone();
    let request_task = tokio::spawn(async move {
        request_client
            .get_block(tonic::Request::new(BlockRequest {
                hash_or_height: height.0.to_be_bytes().to_vec(),
            }))
            .await
    });
    mock_read_service
        .expect_request(ReadRequest::RawBlock(HashOrHeight::Height(height)))
        .await
        .respond(ReadResponse::RawBlock(Some(SerializedBlock::from(vec![
            0u8;
            4
        ]))));
    let status = request_task
        .await?
        .expect_err("corrupt header bytes should fail");
    assert_eq!(status.code(), tonic::Code::Internal);

    // A hash query whose returned raw bytes have a different header hash fails with Internal.
    let other_block: Arc<Block> =
        zebra_test::vectors::BLOCK_MAINNET_2_BYTES.zcash_deserialize_into()?;
    let mut request_client = client.clone();
    let request_task = tokio::spawn(async move {
        request_client
            .get_block(tonic::Request::new(BlockRequest {
                hash_or_height: expected_hash.bytes_in_display_order().to_vec(),
            }))
            .await
    });
    mock_read_service
        .expect_request(ReadRequest::RawBlock(HashOrHeight::Hash(expected_hash)))
        .await
        .respond(ReadResponse::RawBlock(Some(SerializedBlock::from(
            other_block.as_ref(),
        ))));
    let status = request_task
        .await?
        .expect_err("mismatched block bytes should fail");
    assert_eq!(status.code(), tonic::Code::Internal);

    // An incomplete/unavailable state read error returns Unavailable.
    let mut request_client = client.clone();
    let request_task = tokio::spawn(async move {
        request_client
            .get_block(tonic::Request::new(BlockRequest {
                hash_or_height: height.0.to_be_bytes().to_vec(),
            }))
            .await
    });
    mock_read_service
        .expect_request(ReadRequest::RawBlock(HashOrHeight::Height(height)))
        .await
        .respond(Err(BoxError::from(
            zebra_state::BlockReadError::BlockBodyUnavailable { height },
        )));
    let status = request_task
        .await?
        .expect_err("incomplete body read error should fail");
    assert_eq!(status.code(), tonic::Code::Unavailable);

    Ok(())
}

/// Tests `BlockAndHash::try_from_serialized` across Mainnet (1,487-byte header) and Regtest
/// (177-byte header), plus end-to-end `GetBlock` parity against a populated finalized state.
#[tokio::test(flavor = "multi_thread")]
async fn get_block_raw_bytes_parity() -> Result<()> {
    let _init_guard = zebra_test::init();

    // Regtest headers use a shorter 36-byte Equihash solution (177-byte header total).
    let regtest_block = regtest_genesis_block();
    let regtest_hash = regtest_block.hash();
    let (actual_regtest, parsed_hash) =
        BlockAndHash::try_from_serialized(SerializedBlock::from(regtest_block.as_ref()))
            .expect("regtest header should deserialize");
    assert_eq!(parsed_hash, regtest_hash);
    assert_eq!(
        actual_regtest,
        BlockAndHash::new(regtest_hash, regtest_block.clone())
    );

    // Finalized Mainnet blocks served by `ReadStateService` via `GetBlock` must match
    // `BlockAndHash::new` byte for byte.
    let blocks: Vec<Arc<Block>> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
        .values()
        .map(|bytes| bytes.zcash_deserialize_into().unwrap())
        .collect();
    let (_state, read_state, _tip, _tip_change) =
        zebra_state::populated_state(blocks.clone(), &Mainnet).await;

    let listen_addr: std::net::SocketAddr = "127.0.0.1:0"
        .parse()
        .expect("hard-coded IP and u16 port should parse successfully");
    let (mock_chain_tip_change, _tip_sender) = MockChainTip::new();
    let (mempool_tx_sender, _) = tokio::sync::broadcast::channel(1);
    let mempool_tx_subscriber = MempoolTxSubscriber::new(mempool_tx_sender);
    let (_server_task, listen_addr) = indexer::server::init(
        listen_addr,
        read_state,
        mock_chain_tip_change,
        mempool_tx_subscriber,
    )
    .await
    .map_err(|err| eyre!(err))?;

    let endpoint = tonic::transport::channel::Endpoint::new(format!("http://{listen_addr}"))
        .unwrap()
        .timeout(Duration::from_secs(2));
    let mut client = IndexerClient::connect(endpoint)
        .await
        .expect("server should receive connection");

    for block in blocks {
        let height = block.coinbase_height().expect("block has coinbase height");
        let hash = block.hash();
        let expected = BlockAndHash::new(hash, block.clone());
        assert_eq!(expected.data, block.zcash_serialize_to_vec()?);

        let by_height = client
            .get_block(tonic::Request::new(BlockRequest {
                hash_or_height: height.0.to_be_bytes().to_vec(),
            }))
            .await?
            .into_inner();
        assert_eq!(by_height, expected);

        let by_hash = client
            .get_block(tonic::Request::new(BlockRequest {
                hash_or_height: hash.bytes_in_display_order().to_vec(),
            }))
            .await?
            .into_inner();
        assert_eq!(by_hash, expected);
    }

    Ok(())
}

async fn test_chain_tip_change(
    mut client: IndexerClient<tonic::transport::Channel>,
    mock_chain_tip_sender: MockChainTipSender,
) -> Result<()> {
    let request = tonic::Request::new(Empty {});
    let mut response = client.chain_tip_change(request).await?.into_inner();
    mock_chain_tip_sender.send_best_tip_height(Height::MIN);
    mock_chain_tip_sender.send_best_tip_hash(zebra_chain::block::Hash([0; 32]));

    tokio::time::timeout(Duration::from_secs(3), response.next())
        .await
        .expect("should receive chain tip change notification before timeout")
        .expect("response stream should not be empty")
        .expect("chain tip change response should not be an error message");

    Ok(())
}

async fn test_mempool_change(
    mut client: IndexerClient<tonic::transport::Channel>,
    mempool_transaction_sender: tokio::sync::broadcast::Sender<MempoolChange>,
) -> Result<()> {
    let request = tonic::Request::new(Empty {});
    let mut response = client.mempool_change(request).await?.into_inner();

    let change_tx_ids = [UnminedTxId::Legacy(transaction::Hash::from([0; 32]))]
        .into_iter()
        .collect();

    mempool_transaction_sender
        .send(MempoolChange::added(change_tx_ids))
        .expect("rpc server should have a receiver");

    tokio::time::timeout(Duration::from_secs(3), response.next())
        .await
        .expect("should receive chain tip change notification before timeout")
        .expect("response stream should not be empty")
        .expect("chain tip change response should not be an error message");

    Ok(())
}

async fn start_server_and_get_client() -> Result<(
    JoinHandle<Result<(), BoxError>>,
    IndexerClient<tonic::transport::Channel>,
    MockService<ReadRequest, ReadResponse, PanicAssertion, BoxError>,
    MockChainTipSender,
    broadcast::Sender<MempoolChange>,
)> {
    let listen_addr: std::net::SocketAddr = "127.0.0.1:0"
        .parse()
        .expect("hard-coded IP and u16 port should parse successfully");

    let mock_read_service = MockService::build()
        .with_max_request_delay(Duration::from_secs(2))
        .for_unit_tests();

    let (mock_chain_tip_change, mock_chain_tip_change_sender) = MockChainTip::new();
    let (mempool_transaction_sender, _) = tokio::sync::broadcast::channel(1);
    let mempool_tx_subscriber = MempoolTxSubscriber::new(mempool_transaction_sender.clone());
    let (server_task, listen_addr) = indexer::server::init(
        listen_addr,
        mock_read_service.clone(),
        mock_chain_tip_change,
        mempool_tx_subscriber.clone(),
    )
    .await
    .map_err(|err| eyre!(err))?;

    let endpoint = tonic::transport::channel::Endpoint::new(format!("http://{listen_addr}"))
        .unwrap()
        .timeout(Duration::from_secs(2));

    // connect to the gRPC server
    let client = IndexerClient::connect(endpoint)
        .await
        .expect("server should receive connection");

    Ok((
        server_task,
        client,
        mock_read_service,
        mock_chain_tip_change_sender,
        mempool_transaction_sender,
    ))
}

/// Waits up to 2 seconds for `condition` to hold.
async fn wait_for(condition: impl Fn() -> bool) -> bool {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok()
}

/// Tests that a real gRPC client receives every queued `MempoolChange` message, then the
/// terminal `ABORTED` status, when the server's mempool subscription lags.
#[tokio::test]
async fn mempool_change_delivers_queued_messages_before_lag_status_over_grpc() -> Result<()> {
    let _init_guard = zebra_test::init();

    let (_server_task, mut client, _read_service, _tip_sender, mempool_sender) =
        start_server_and_get_client().await?;
    let mut response = client.mempool_change(Empty {}).await?.into_inner();
    assert!(
        wait_for(|| mempool_sender.receiver_count() == 1).await,
        "mempool_change task should subscribe"
    );

    let queued_hashes: HashSet<Vec<u8>> = (1..=3u8).map(|byte| vec![byte; 32]).collect();
    let queued_tx_ids = (1..=3u8)
        .map(|byte| UnminedTxId::Legacy(transaction::Hash::from([byte; 32])))
        .collect();
    mempool_sender
        .send(MempoolChange::added(queued_tx_ids))
        .expect("mempool_change task should be subscribed");
    assert!(
        wait_for(|| mempool_sender.is_empty()).await,
        "mempool_change task should receive the queued batch"
    );

    // Overflow the capacity-1 broadcast channel so the task's next receive lags.
    for byte in [0xfeu8, 0xff] {
        let tx_ids = [UnminedTxId::Legacy(transaction::Hash::from([byte; 32]))]
            .into_iter()
            .collect();
        mempool_sender
            .send(MempoolChange::added(tx_ids))
            .expect("mempool_change task should still be subscribed");
    }

    let mut received_hashes = HashSet::new();
    for _ in 0..queued_hashes.len() {
        let message = tokio::time::timeout(Duration::from_secs(3), response.message())
            .await
            .expect("queued message should arrive before the timeout")?
            .expect("queued message should arrive before the stream ends");
        received_hashes.insert(message.tx_hash);
    }
    assert_eq!(received_hashes, queued_hashes);

    let status = tokio::time::timeout(Duration::from_secs(3), response.message())
        .await
        .expect("terminal status should arrive before the timeout")
        .expect_err("the stream should end with the lag status after the queued messages");
    assert_eq!(status.code(), tonic::Code::Aborted);
    assert!(
        response.message().await?.is_none(),
        "the stream should end after the terminal status"
    );

    Ok(())
}

/// Tests that cancelling a `MempoolChange` call on a real gRPC client stops its server task while
/// the connection stays open.
#[tokio::test]
async fn mempool_change_task_stops_when_grpc_client_cancels() -> Result<()> {
    let _init_guard = zebra_test::init();

    let (_server_task, mut client, _read_service, _tip_sender, mempool_sender) =
        start_server_and_get_client().await?;
    let response = client.mempool_change(Empty {}).await?.into_inner();
    assert!(
        wait_for(|| mempool_sender.receiver_count() == 1).await,
        "mempool_change task should subscribe"
    );

    drop(response);

    assert!(
        wait_for(|| mempool_sender.receiver_count() == 0).await,
        "mempool_change task should stop after the client cancels the call"
    );

    Ok(())
}
