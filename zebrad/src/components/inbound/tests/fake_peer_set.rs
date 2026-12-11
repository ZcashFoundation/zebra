//! Inbound service tests with a fake peer set.

#![allow(clippy::unwrap_in_result)]

use std::{collections::HashSet, net::SocketAddr, str::FromStr, sync::Arc, time::Duration};

use futures::{FutureExt, Stream};
use tokio::{sync::oneshot, task::JoinHandle, time::timeout};
use tower::{buffer::Buffer, builder::ServiceBuilder, util::BoxService, Service, ServiceExt};
use tracing::{Instrument, Span};

use zebra_chain::{
    amount::Amount,
    block::{Block, Height},
    fmt::humantime_seconds,
    parameters::{
        Network::{self, *},
        ShieldedPoolFreezes,
    },
    serialization::{DateTime32, ZcashDeserializeInto},
    transaction::{Hash as TxHash, UnminedTx, UnminedTxId, VerifiedUnminedTx},
};
use zebra_consensus::{
    error::TransactionError, router::RouterError, transaction, Config as ConsensusConfig,
    VerifyBlockError,
};
use zebra_network::{
    constants::{
        ADDR_RESPONSE_LIMIT_DENOMINATOR, DEFAULT_MAX_CONNS_PER_IP, MAX_ADDRS_IN_ADDRESS_BOOK,
    },
    types::{MetaAddr, PeerServices},
    AddressBook, InventoryResponse, MisbehaviorReport, PeerSocketAddr, Request, Response,
};
use zebra_node_services::mempool;
use zebra_rpc::SubmitBlockChannel;
use zebra_state::{
    ChainTipBlock, ChainTipChange, ChainTipSender, CheckpointVerifiedBlock, Config as StateConfig,
    LatestChainTip, CHAIN_TIP_UPDATE_WAIT_LIMIT,
};
use zebra_test::mock_service::{MockService, PanicAssertion};

use crate::{
    components::{
        inbound::{
            downloads::{HeightLimitError, MAX_INBOUND_CONCURRENCY},
            Inbound, InboundSetupData, Setup, GETDATA_MAX_TRANSACTION_COUNT,
        },
        mempool::{
            gossip_mempool_transaction_id, Config as MempoolConfig, Mempool, MempoolError,
            SameEffectsChainRejectionError, UnboxMempoolError,
        },
        sync::{self, BlockGossipError, SyncStatus, BLOCK_VERIFY_TIMEOUT},
    },
    BoxError,
};

use InventoryResponse::*;

/// Maximum time to wait for a network service request.
///
/// The default [`MockService`] value can be too short for some of these tests that take a little
/// longer than expected to actually send the network request.
///
/// Increasing this value causes the tests to take longer to complete, so it can't be too large.
const MAX_PEER_SET_REQUEST_DELAY: Duration = Duration::from_millis(500);

#[tokio::test(flavor = "multi_thread")]
async fn inbound_propagates_incomplete_block_body_errors() {
    use zebra_state::BlockReadError;

    let _init_guard = zebra_test::init();
    timeout(Duration::from_secs(30), async {
        let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
            .zcash_deserialize_into()
            .unwrap();
        let hash = block.hash();
        let height = block.coinbase_height().unwrap();
        let mut state: MockService<_, _, PanicAssertion, BoxError> =
            MockService::build().for_unit_tests();
        let state_service = Buffer::new(BoxService::new(state.clone()), 1);
        let (_tip_sender, tip, _tip_change) = ChainTipSender::new(None, &Mainnet);
        let (verifier, _calls) = recording_block_verifier();
        let (mut inbound, _peers, mut misbehavior) =
            setup_gossiped_block_misbehavior_with_state(verifier, state_service, tip).await;

        for (state_response, expected) in [
            (
                Ok(zebra_state::Response::Block(Some(block.clone()))),
                Ok(Response::Blocks(vec![Available((block.clone(), None))])),
            ),
            (
                Ok(zebra_state::Response::Block(None)),
                Ok(Response::Blocks(vec![Missing(hash)])),
            ),
            (
                Err(BoxError::from(BlockReadError::BlockBodyUnavailable {
                    height,
                })),
                Err(BlockReadError::BlockBodyUnavailable { height }),
            ),
        ] {
            let request = Request::BlocksByHash([hash].into());
            let query = async { inbound.ready().await.unwrap().call(request).await };
            let respond = async {
                state
                    .expect_request(zebra_state::Request::Block(hash.into()))
                    .await
                    .respond(state_response);
            };
            let (response, ()) = tokio::join!(query, respond);
            match expected {
                Ok(expected) => assert_eq!(response.unwrap(), expected),
                Err(expected) => assert_eq!(
                    response.unwrap_err().downcast_ref::<BlockReadError>(),
                    Some(&expected),
                ),
            }
            assert!(matches!(
                misbehavior.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_mempool_requests_return_empty_inventory() {
    let (
        inbound_service,
        _mempool_guard,
        _committed_blocks,
        _added_transactions,
        _mock_tx_verifier,
        mut peer_set,
        _state_guard,
        _chain_tip_change,
        sync_gossip_task_handle,
        tx_gossip_task_handle,
    ) = setup(false).await;

    let response = timeout(
        Duration::from_secs(1),
        inbound_service.oneshot(Request::MempoolTransactionIds),
    )
    .await
    .expect("the empty mempool must answer promptly")
    .expect("the initialized mempool answers transaction ID requests");
    // A nil response sends nothing on the wire and leaves the peer waiting for its timeout.
    assert_eq!(response, Response::TransactionIds(Vec::new()));
    peer_set.expect_no_requests().await;
    sync_gossip_task_handle.abort();
    tx_gossip_task_handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn mempool_requests_for_transactions() {
    let (
        inbound_service,
        _mempool_guard,
        _committed_blocks,
        added_transactions,
        _mock_tx_verifier,
        mut peer_set,
        _state_guard,
        _chain_tip_change,
        sync_gossip_task_handle,
        tx_gossip_task_handle,
    ) = setup(true).await;

    let added_transactions: Vec<UnminedTx> = added_transactions
        .iter()
        .map(|t| t.transaction.clone())
        .collect();
    let added_transaction_ids: Vec<UnminedTxId> = added_transactions.iter().map(|t| t.id).collect();

    // Test `Request::MempoolTransactionIds`
    let response = inbound_service
        .clone()
        .oneshot(Request::MempoolTransactionIds)
        .await;
    // Even an empty mempool must produce an inventory reply, not leave the peer waiting.
    match response {
        Ok(Response::TransactionIds(response)) => assert_eq!(response, added_transaction_ids),
        response => panic!("Mempool requests must return transaction IDs, got {response:?}"),
    }

    // Test `Request::TransactionsById`
    let hash_set = added_transaction_ids
        .iter()
        .copied()
        .collect::<HashSet<_>>();

    let response = inbound_service
        .clone()
        .oneshot(Request::TransactionsById(hash_set))
        .await;

    match response {
        Ok(Response::Transactions(response)) => {
            assert_eq!(
                response,
                added_transactions
                    .into_iter()
                    .map(|tx| Available((tx, None)))
                    .collect::<Vec<_>>(),
            )
        }
        _ => unreachable!("`TransactionsById` requests should always respond `Ok(Vec<UnminedTx>)`"),
    };

    // check that nothing unexpected happened
    peer_set.expect_no_requests().await;

    let sync_gossip_result = sync_gossip_task_handle.now_or_never();
    assert!(
        sync_gossip_result.is_none(),
        "unexpected error or panic in sync gossip task: {sync_gossip_result:?}",
    );

    let tx_gossip_result = tx_gossip_task_handle.now_or_never();
    assert!(
        tx_gossip_result.is_none(),
        "unexpected error or panic in transaction gossip task: {tx_gossip_result:?}",
    );
}

/// Check that a transaction request with more IDs than [`GETDATA_MAX_TRANSACTION_COUNT`] is
/// capped before the mempool lookup, so the response (including `Missing` entries) covers only
/// the capped set, matching the block path.
///
/// Regression test for <https://github.com/ZcashFoundation/zebra/issues/10566>.
#[tokio::test(flavor = "multi_thread")]
async fn inbound_transactions_by_id_request_is_capped() {
    let (
        inbound_service,
        _mempool_guard,
        _committed_blocks,
        _added_transactions,
        _mock_tx_verifier,
        mut peer_set,
        _state_guard,
        _chain_tip_change,
        sync_gossip_task_handle,
        tx_gossip_task_handle,
    ) = setup(false).await;

    // A request for twice the cap, all for transactions the mempool doesn't have.
    let req_tx_ids: HashSet<UnminedTxId> = (0..2 * GETDATA_MAX_TRANSACTION_COUNT as u32)
        .map(|i| {
            let mut bytes = [0u8; 32];
            bytes[..4].copy_from_slice(&i.to_le_bytes());
            UnminedTxId::from_legacy_id(TxHash(bytes))
        })
        .collect();
    assert_eq!(req_tx_ids.len(), 2 * GETDATA_MAX_TRANSACTION_COUNT);

    let response = inbound_service
        .clone()
        .oneshot(Request::TransactionsById(req_tx_ids.clone()))
        .await;

    match response {
        Ok(Response::Transactions(response)) => {
            // Only the capped set is looked up and reported missing;
            // the rest of the request is ignored.
            assert_eq!(response.len(), GETDATA_MAX_TRANSACTION_COUNT);
            for tx in &response {
                match tx {
                    Missing(id) => assert!(
                        req_tx_ids.contains(id),
                        "every reported ID must come from the request"
                    ),
                    Available(_) => {
                        panic!("the mempool has none of the requested transactions")
                    }
                }
            }
        }
        _ => unreachable!(
            "`TransactionsById` requests should always respond `Ok(Vec<InventoryResponse>)`, got {response:?}"
        ),
    };

    // check that nothing unexpected happened
    peer_set.expect_no_requests().await;

    let sync_gossip_result = sync_gossip_task_handle.now_or_never();
    assert!(
        sync_gossip_result.is_none(),
        "unexpected error or panic in sync gossip task: {sync_gossip_result:?}",
    );

    let tx_gossip_result = tx_gossip_task_handle.now_or_never();
    assert!(
        tx_gossip_result.is_none(),
        "unexpected error or panic in transaction gossip task: {tx_gossip_result:?}",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn mempool_push_transaction() -> Result<(), crate::BoxError> {
    // get a block that has at least one non coinbase transaction
    let block: Arc<Block> =
        zebra_test::vectors::BLOCK_MAINNET_982681_BYTES.zcash_deserialize_into()?;

    // use the first transaction that is not coinbase
    let tx = block.transactions[1].clone();
    let test_transaction_id = tx.unmined_id();

    let (
        inbound_service,
        _mempool_guard,
        _committed_blocks,
        _added_transactions,
        mut tx_verifier,
        mut peer_set,
        _state_guard,
        _chain_tip_change,
        sync_gossip_task_handle,
        tx_gossip_task_handle,
    ) = setup(false).await;

    // Test `Request::PushTransaction`
    let request = inbound_service.clone().oneshot(Request::PushTransaction(
        tx.clone().into(),
        Some(PeerSocketAddr::from(([192, 168, 180, 9], 10_000))),
    ));
    // Simulate a successful transaction verification
    let verification = tx_verifier.expect_request_that(|_| true).map(|responder| {
        let transaction = responder.request().clone().transaction;

        // Set a dummy fee and sigops.
        responder.respond(transaction::MempoolResponse::from(
            VerifiedUnminedTx::new(
                transaction,
                Amount::try_from(1_000_000).expect("valid amount"),
                0,
                0,
                std::sync::Arc::new(vec![]),
            )
            .expect("verification should pass"),
        ));
    });

    let (push_response, _) = futures::join!(request, verification);

    assert_eq!(
        push_response.expect("unexpected error response from inbound service"),
        Response::Nil,
        "`PushTransaction` requests should always respond `Ok(Nil)`",
    );

    let mempool_response =
        wait_for_mempool_transaction(&inbound_service, test_transaction_id).await;

    assert_eq!(
        mempool_response.expect("unexpected error response from mempool"),
        Response::TransactionIds(vec![test_transaction_id]),
        "Mempool requests should always return transaction IDs, including an empty list",
    );

    // Make sure there is an additional request broadcasting the
    // inserted transaction to peers.
    let mut hs = HashSet::new();
    hs.insert(tx.unmined_id());
    peer_set
        .expect_request(Request::AdvertiseTransactionIds(hs, None))
        .await
        .respond(Response::Nil);

    let sync_gossip_result = sync_gossip_task_handle.now_or_never();
    assert!(
        sync_gossip_result.is_none(),
        "unexpected error or panic in sync gossip task: {sync_gossip_result:?}",
    );

    let tx_gossip_result = tx_gossip_task_handle.now_or_never();
    assert!(
        tx_gossip_result.is_none(),
        "unexpected error or panic in transaction gossip task: {tx_gossip_result:?}",
    );

    Ok(())
}

/// The inbound service must route a directly pushed transaction that carries a
/// sending peer through the per-peer-capped mempool path
/// ([`mempool::Request::QueueFromPeer`]), and only fall back to the uncapped
/// [`mempool::Request::Queue`] path for a source-less local/internal push.
///
/// Routing a peer push through `Queue` was the actual bypass: it dropped the
/// peer address, so the downloader's per-peer cap never applied. The downloader
/// already enforced the cap for source-tagged candidates before this fix, so the
/// regression lives in this routing decision, not in the downloader.
///
/// Regression test for `GHSA-m9xx-8rcj-vmgp`.
#[tokio::test(flavor = "multi_thread")]
async fn push_transaction_routing_enforces_per_peer_source() -> Result<(), crate::BoxError> {
    let _init_guard = zebra_test::init();

    let network = Mainnet;
    let consensus_config = ConsensusConfig::default();
    let state_config = StateConfig::ephemeral();

    let address_book = AddressBook::new(
        SocketAddr::from_str("0.0.0.0:0").unwrap(),
        &Mainnet,
        DEFAULT_MAX_CONNS_PER_IP,
        Span::none(),
    );
    let address_book = Arc::new(std::sync::Mutex::new(address_book));

    // The push path only touches the mempool; the state and block verifier are
    // wired up because `Inbound` requires them, but are never driven here.
    let (state, _read_only_state_service, latest_chain_tip, _chain_tip_change) = zebra_state::init(
        state_config,
        &network,
        Height::MAX,
        ShieldedPoolFreezes::builtin(&network),
        0,
    )
    .await;
    let state_service = ServiceBuilder::new().buffer(1).service(state);

    let (block_verifier, _transaction_verifier, _groth16_download_handle, _max_checkpoint_height) =
        zebra_consensus::router::init_test(consensus_config, &network, state_service.clone()).await;

    let peer_set = MockService::build()
        .with_max_request_delay(MAX_PEER_SET_REQUEST_DELAY)
        .for_unit_tests();
    let buffered_peer_set = Buffer::new(BoxService::new(peer_set), 10);

    // Keep a handle to the mock mempool so we can assert on the request the
    // inbound service routes to it.
    let mut mempool_service: MockService<mempool::Request, mempool::Response, PanicAssertion> =
        MockService::build()
            .with_max_request_delay(MAX_PEER_SET_REQUEST_DELAY)
            .for_unit_tests();
    let buffered_mempool = Buffer::new(BoxService::new(mempool_service.clone()), 10);

    let (setup_tx, setup_rx) = oneshot::channel();
    let inbound_service = ServiceBuilder::new()
        .load_shed()
        .service(Inbound::new(MAX_INBOUND_CONCURRENCY, setup_rx));
    let inbound_service = BoxService::new(inbound_service);
    let inbound_service = ServiceBuilder::new().buffer(1).service(inbound_service);

    let (misbehavior_sender, _misbehavior_rx) = tokio::sync::mpsc::channel(1);
    let setup_data = InboundSetupData {
        address_book,
        block_download_peer_set: buffered_peer_set,
        block_verifier,
        mempool: buffered_mempool,
        state: state_service,
        latest_chain_tip,
        misbehavior_sender,
    };
    let r = setup_tx.send(setup_data);
    // We can't expect or unwrap because the returned Result does not implement Debug.
    assert!(r.is_ok(), "unexpected setup channel send failure");

    // A non-coinbase transaction to push.
    let block: Arc<Block> =
        zebra_test::vectors::BLOCK_MAINNET_982681_BYTES.zcash_deserialize_into()?;
    let unmined_tx: UnminedTx = block.transactions[1].clone().into();

    // A push tagged with a sending peer is routed through the per-peer-capped path.
    let peer = PeerSocketAddr::from(([192, 168, 180, 9], 10_000));
    let request = inbound_service
        .clone()
        .oneshot(Request::PushTransaction(unmined_tx.clone(), Some(peer)));
    let expected = mempool_service
        .expect_request(mempool::Request::QueueFromPeer {
            candidates: vec![mempool::Gossip::Tx(unmined_tx.clone())],
            source: *peer,
        })
        .map(|responder| responder.respond(mempool::Response::Queued(vec![])));
    let (push_response, _) = futures::join!(request, expected);
    assert_eq!(
        push_response.expect("unexpected error response from inbound service"),
        Response::Nil,
        "a peer-sourced push must be accepted and routed to `QueueFromPeer`",
    );

    // A source-less push (local/internal) stays on the uncapped `Queue` path.
    let request = inbound_service
        .clone()
        .oneshot(Request::PushTransaction(unmined_tx.clone(), None));
    let expected = mempool_service
        .expect_request(mempool::Request::Queue(vec![mempool::Gossip::Tx(
            unmined_tx,
        )]))
        .map(|responder| responder.respond(mempool::Response::Queued(vec![])));
    let (push_response, _) = futures::join!(request, expected);
    assert_eq!(
        push_response.expect("unexpected error response from inbound service"),
        Response::Nil,
        "a source-less push must be accepted and routed to `Queue`",
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn mempool_advertise_transaction_ids() -> Result<(), crate::BoxError> {
    // get a block that has at least one non coinbase transaction
    let block: Block = zebra_test::vectors::BLOCK_MAINNET_982681_BYTES.zcash_deserialize_into()?;

    // use the first transaction that is not coinbase
    let test_transaction = block
        .transactions
        .into_iter()
        .find(|tx| !tx.is_coinbase())
        .expect("at least one non-coinbase transaction");
    let test_transaction_id = test_transaction.unmined_id();
    let txs = HashSet::from_iter([test_transaction_id]);

    let (
        inbound_service,
        _mempool_guard,
        _committed_blocks,
        _added_transactions,
        mut tx_verifier,
        mut peer_set,
        _state_guard,
        _chain_tip_change,
        sync_gossip_task_handle,
        tx_gossip_task_handle,
    ) = setup(false).await;

    // Test `Request::AdvertiseTransactionIds`
    let request = inbound_service
        .clone()
        .oneshot(Request::AdvertiseTransactionIds(txs.clone(), None));
    // Ensure the mocked peer set responds
    let peer_set_responder =
        peer_set
            .expect_request(Request::TransactionsById(txs))
            .map(|responder| {
                let unmined_transaction = UnminedTx::from(test_transaction.clone());
                responder.respond(Response::Transactions(vec![Available((
                    unmined_transaction,
                    None,
                ))]))
            });
    // Simulate a successful transaction verification
    let verification = tx_verifier.expect_request_that(|_| true).map(|responder| {
        let transaction = responder.request().clone().transaction;

        // Set a dummy fee and sigops.
        responder.respond(transaction::MempoolResponse::from(
            VerifiedUnminedTx::new(
                transaction,
                Amount::try_from(1_000_000).expect("valid amount"),
                0,
                0,
                std::sync::Arc::new(vec![]),
            )
            .expect("verification should pass"),
        ));
    });

    let (advertise_response, _, _) = futures::join!(request, peer_set_responder, verification);

    assert_eq!(
        advertise_response.expect("unexpected error response from inbound service"),
        Response::Nil,
        "`AdvertiseTransactionIds` requests should always respond `Ok(Nil)`",
    );

    let mempool_response =
        wait_for_mempool_transaction(&inbound_service, test_transaction_id).await;

    assert_eq!(
        mempool_response.expect("unexpected error response from mempool"),
        Response::TransactionIds(vec![test_transaction_id]),
        "Mempool requests should always return transaction IDs, including an empty list",
    );

    // Make sure there is an additional request broadcasting the
    // inserted transaction to peers.
    let mut hs = HashSet::new();
    hs.insert(test_transaction.unmined_id());
    peer_set
        .expect_request(Request::AdvertiseTransactionIds(hs, None))
        .await
        .respond(Response::Nil);

    let sync_gossip_result = sync_gossip_task_handle.now_or_never();
    assert!(
        sync_gossip_result.is_none(),
        "unexpected error or panic in sync gossip task: {sync_gossip_result:?}",
    );

    let tx_gossip_result = tx_gossip_task_handle.now_or_never();
    assert!(
        tx_gossip_result.is_none(),
        "unexpected error or panic in transaction gossip task: {tx_gossip_result:?}",
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn mempool_transaction_expiration() -> Result<(), crate::BoxError> {
    // Get a block that has at least one non coinbase transaction
    let block: Block = zebra_test::vectors::BLOCK_MAINNET_982681_BYTES.zcash_deserialize_into()?;

    // Use the first transaction that is not coinbase to test expiration
    let tx1 = &*(block.transactions[1]).clone();
    let mut tx1_id = tx1.unmined_id();

    // Change the expiration height of the transaction to block 3
    let mut tx1 = tx1.clone();
    tx1.set_expiry_height(zebra_chain::block::Height(3));

    // Use the second transaction that is not coinbase to trigger `remove_expired_transactions()`
    let tx2 = block.transactions[2].clone();
    let mut tx2_id = tx2.unmined_id();

    // Get services
    let (
        inbound_service,
        mempool,
        _committed_blocks,
        _added_transactions,
        mut tx_verifier,
        mut peer_set,
        state_service,
        _chain_tip_change,
        sync_gossip_task_handle,
        tx_gossip_task_handle,
    ) = setup(false).await;

    // Push test transaction
    let request = inbound_service.clone().oneshot(Request::PushTransaction(
        Arc::new(tx1.clone()).into(),
        Some(PeerSocketAddr::from(([192, 168, 180, 9], 10_000))),
    ));
    // Simulate a successful transaction verification
    let verification = tx_verifier.expect_request_that(|_| true).map(|responder| {
        tx1_id = responder.request().transaction.id;
        let transaction = responder.request().clone().transaction;

        // Set a dummy fee and sigops.
        responder.respond(transaction::MempoolResponse::from(
            VerifiedUnminedTx::new(
                transaction,
                Amount::try_from(1_000_000).expect("valid amount"),
                0,
                0,
                std::sync::Arc::new(vec![]),
            )
            .expect("verification should pass"),
        ));
    });

    let (push_response, _) = futures::join!(request, verification);

    assert_eq!(
        push_response.expect("unexpected error response from inbound service"),
        Response::Nil,
        "`PushTransaction` requests should always respond `Ok(Nil)`",
    );

    let mempool_response = wait_for_mempool_transaction(&inbound_service, tx1_id).await;

    assert_eq!(
        mempool_response.expect("unexpected error response from mempool"),
        Response::TransactionIds(vec![tx1_id]),
        "Mempool requests should always return transaction IDs, including an empty list",
    );

    // Add a new block to the state (make the chain tip advance)
    let block_two: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_2_BYTES
        .zcash_deserialize_into()
        .unwrap();
    state_service
        .clone()
        .oneshot(zebra_state::Request::CommitCheckpointVerifiedBlock(
            block_two.clone().into(),
        ))
        .await
        .unwrap();

    // Test transaction 1 is gossiped
    let mut hs = HashSet::new();
    hs.insert(tx1_id);

    // Transaction and block IDs are gossiped in either order.
    let possible_requests = &mut [
        Request::AdvertiseTransactionIds(hs, None),
        Request::AdvertiseBlock(block_two.hash(), None),
    ]
    .to_vec();

    peer_set
        .expect_request_that(|request| {
            let is_possible = possible_requests.contains(request);

            *possible_requests = possible_requests
                .clone()
                .into_iter()
                .filter(|possible| possible != request)
                .collect();

            is_possible
        })
        .await
        .respond(Response::Nil);

    peer_set
        .expect_request_that(|request| {
            let is_possible = possible_requests.contains(request);

            *possible_requests = possible_requests
                .clone()
                .into_iter()
                .filter(|possible| possible != request)
                .collect();

            is_possible
        })
        .await
        .respond(Response::Nil);

    // Make sure tx1 is still in the mempool as it is not expired yet.
    let request = inbound_service
        .clone()
        .oneshot(Request::MempoolTransactionIds)
        .await;

    assert_eq!(
        request.expect("the initialized mempool answers transaction ID requests"),
        Response::TransactionIds(vec![tx1_id]),
    );

    // As our test transaction will expire at a block height greater or equal to 3 we need to push block 3.
    let block_three: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_3_BYTES
        .zcash_deserialize_into()
        .unwrap();
    state_service
        .clone()
        .oneshot(zebra_state::Request::CommitCheckpointVerifiedBlock(
            block_three.clone().into(),
        ))
        .await
        .unwrap();

    // Wait for the block gossip request.
    peer_set
        .expect_request(Request::AdvertiseBlock(block_three.hash(), None))
        .await
        .respond(Response::Nil);

    // Push a second transaction to trigger `remove_expired_transactions()`
    let request = inbound_service.clone().oneshot(Request::PushTransaction(
        tx2.clone().into(),
        Some(PeerSocketAddr::from(([192, 168, 180, 9], 10_000))),
    ));
    // Simulate a successful transaction verification
    let verification = tx_verifier.expect_request_that(|_| true).map(|responder| {
        tx2_id = responder.request().transaction.id;
        let transaction = responder.request().clone().transaction;

        // Set a dummy fee and sigops.
        responder.respond(transaction::MempoolResponse::from(
            VerifiedUnminedTx::new(
                transaction,
                Amount::try_from(1_000_000).expect("valid amount"),
                0,
                0,
                std::sync::Arc::new(vec![]),
            )
            .expect("verification should pass"),
        ));
    });

    let (push_response, _) = futures::join!(request, verification);

    assert_eq!(
        push_response.expect("unexpected error response from inbound service"),
        Response::Nil,
        "`PushTransaction` requests should always respond `Ok(Nil)`",
    );

    let mempool_response = wait_for_mempool_transaction(&inbound_service, tx2_id).await;

    // Only tx2 will be in the mempool while tx1 was expired
    assert_eq!(
        mempool_response.expect("unexpected error response from mempool"),
        Response::TransactionIds(vec![tx2_id]),
        "Mempool requests should always return transaction IDs, including an empty list",
    );

    // Check if tx1 was added to the rejected list as well
    let response = mempool
        .clone()
        .oneshot(mempool::Request::Queue(vec![tx1_id.into()]))
        .await
        .unwrap();

    let queued_responses = match response {
        mempool::Response::Queued(queue_responses) => queue_responses,
        _ => unreachable!("will never happen in this test"),
    };

    assert_eq!(queued_responses.len(), 1);
    assert_eq!(
        queued_responses
            .into_iter()
            .next()
            .unwrap()
            .unbox_mempool_error(),
        MempoolError::StorageEffectsChain(SameEffectsChainRejectionError::Expired)
    );

    // Wait for transaction 2 to be gossiped.

    let mut hs = HashSet::new();
    hs.insert(tx2_id);
    peer_set
        .expect_request(Request::AdvertiseTransactionIds(hs, None))
        .await
        .respond(Response::Nil);

    // Add all the rest of the continuous blocks we have to test tx2 will never expire.
    let more_blocks: Vec<Arc<Block>> = vec![
        zebra_test::vectors::BLOCK_MAINNET_4_BYTES
            .zcash_deserialize_into()
            .unwrap(),
        zebra_test::vectors::BLOCK_MAINNET_5_BYTES
            .zcash_deserialize_into()
            .unwrap(),
        zebra_test::vectors::BLOCK_MAINNET_6_BYTES
            .zcash_deserialize_into()
            .unwrap(),
    ];
    for block in more_blocks {
        state_service
            .clone()
            .oneshot(zebra_state::Request::CommitCheckpointVerifiedBlock(
                block.clone().into(),
            ))
            .await
            .unwrap();

        // Wait for the block gossip request.
        peer_set
            .expect_request(Request::AdvertiseBlock(block.hash(), None))
            .await
            .respond(Response::Nil);

        let request = inbound_service
            .clone()
            .oneshot(Request::MempoolTransactionIds)
            .await;

        // tx2 is still in the mempool as the blockchain progress because the zero expiration height
        assert_eq!(
            request.expect("the initialized mempool answers transaction ID requests"),
            Response::TransactionIds(vec![tx2_id]),
        );
    }

    // check that nothing unexpected happened
    peer_set.expect_no_requests().await;

    let sync_gossip_result = sync_gossip_task_handle.now_or_never();
    assert!(
        sync_gossip_result.is_none(),
        "unexpected error or panic in sync gossip task: {sync_gossip_result:?}",
    );

    let tx_gossip_result = tx_gossip_task_handle.now_or_never();
    assert!(
        tx_gossip_result.is_none(),
        "unexpected error or panic in transaction gossip task: {tx_gossip_result:?}",
    );

    Ok(())
}

/// Test that the inbound downloader rejects blocks above the lookahead limit.
///
/// TODO: also test that it rejects blocks behind the tip limit. (Needs ~100 fake blocks.)
#[tokio::test(flavor = "multi_thread")]
async fn inbound_block_height_lookahead_limit() -> Result<(), crate::BoxError> {
    // Get services
    let (
        inbound_service,
        _mempool,
        _committed_blocks,
        _added_transactions,
        mut tx_verifier,
        mut peer_set,
        state_service,
        mut chain_tip_change,
        sync_gossip_task_handle,
        tx_gossip_task_handle,
    ) = setup(false).await;

    // Get the next block
    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_2_BYTES.zcash_deserialize_into()?;
    let block_hash = block.hash();

    // Push test block hash
    let _request = inbound_service
        .clone()
        .oneshot(Request::AdvertiseBlock(block_hash, None))
        .await?;

    // Block is fetched, and committed to the state
    peer_set
        .expect_request(Request::BlockDownload {
            hash: block_hash,
            advertiser: None,
        })
        .await
        .respond(Response::Blocks(vec![Available((block, None))]));

    // Wait for the chain tip update
    if let Err(timeout_error) = timeout(
        CHAIN_TIP_UPDATE_WAIT_LIMIT,
        chain_tip_change.wait_for_tip_change(),
    )
    .await
    .map(|change_result| change_result.expect("unexpected chain tip update failure"))
    {
        info!(
            timeout = ?humantime_seconds(CHAIN_TIP_UPDATE_WAIT_LIMIT),
            ?timeout_error,
            "timeout waiting for chain tip change after committing block"
        );
    }

    // check that nothing unexpected happened
    peer_set.expect_no_requests().await;
    tx_verifier.expect_no_requests().await;

    // Get a block that is a long way away from genesis
    let block: Arc<Block> =
        zebra_test::vectors::BLOCK_MAINNET_982681_BYTES.zcash_deserialize_into()?;
    let block_hash = block.hash();

    // Push test block hash
    let _request = inbound_service
        .clone()
        .oneshot(Request::AdvertiseBlock(block_hash, None))
        .await?;

    // Block is fetched, but the downloader drops it because it is too high
    peer_set
        .expect_request(Request::BlockDownload {
            hash: block_hash,
            advertiser: None,
        })
        .await
        .respond(Response::Blocks(vec![Available((block, None))]));

    let response = state_service
        .clone()
        .oneshot(zebra_state::Request::Depth(block_hash))
        .await?;
    assert_eq!(response, zebra_state::Response::Depth(None));

    // TODO: check that the block is not queued in the checkpoint verifier or non-finalized state

    // check that nothing unexpected happened
    peer_set.expect_no_requests().await;
    tx_verifier.expect_no_requests().await;

    let sync_gossip_result = sync_gossip_task_handle.now_or_never();
    assert!(
        sync_gossip_result.is_none(),
        "unexpected error or panic in sync gossip task: {sync_gossip_result:?}",
    );

    let tx_gossip_result = tx_gossip_task_handle.now_or_never();
    assert!(
        tx_gossip_result.is_none(),
        "unexpected error or panic in transaction gossip task: {tx_gossip_result:?}",
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
/// Checks that Zebra won't give out its entire address book over a short duration.
async fn caches_getaddr_response() {
    const NUM_ADDRESSES: usize = 20;
    const NUM_REQUESTS: usize = 10;
    const EXPECTED_NUM_RESULTS: usize = NUM_ADDRESSES / ADDR_RESPONSE_LIMIT_DENOMINATOR;

    let _init_guard = zebra_test::init();

    let addrs = (0..NUM_ADDRESSES)
        .map(|idx| format!("127.0.0.{idx}:{idx}"))
        .map(|addr| {
            MetaAddr::new_gossiped_meta_addr(
                addr.parse().unwrap(),
                PeerServices::NODE_NETWORK,
                DateTime32::now(),
            )
        });

    let inbound = {
        let network = Mainnet;
        let consensus_config = ConsensusConfig::default();
        let state_config = StateConfig::ephemeral();
        let address_book = AddressBook::new_with_addrs(
            SocketAddr::from_str("0.0.0.0:0").unwrap(),
            &Mainnet,
            DEFAULT_MAX_CONNS_PER_IP,
            MAX_ADDRS_IN_ADDRESS_BOOK,
            Span::none(),
            addrs,
        );

        let address_book = Arc::new(std::sync::Mutex::new(address_book));

        // UTXO verification doesn't matter for these tests.
        let (state, _read_only_state_service, latest_chain_tip, _chain_tip_change) =
            zebra_state::init(
                state_config.clone(),
                &network,
                Height::MAX,
                ShieldedPoolFreezes::builtin(&network),
                0,
            )
            .await;

        let state_service = ServiceBuilder::new().buffer(1).service(state);

        // Download task panics and timeouts are propagated to the tests that use Groth16 verifiers.
        let (
            block_verifier,
            _transaction_verifier,
            _groth16_download_handle,
            _max_checkpoint_height,
        ) = zebra_consensus::router::init_test(
            consensus_config.clone(),
            &network,
            state_service.clone(),
        )
        .await;

        let peer_set = MockService::build()
            .with_max_request_delay(MAX_PEER_SET_REQUEST_DELAY)
            .for_unit_tests();
        let buffered_peer_set = Buffer::new(BoxService::new(peer_set.clone()), 10);

        let buffered_mempool_service =
            Buffer::new(BoxService::new(MockService::build().for_unit_tests()), 10);
        let (setup_tx, setup_rx) = oneshot::channel();

        let inbound_service = ServiceBuilder::new()
            .load_shed()
            .service(Inbound::new(MAX_INBOUND_CONCURRENCY, setup_rx));
        let inbound_service = BoxService::new(inbound_service);
        let inbound_service = ServiceBuilder::new().buffer(1).service(inbound_service);
        let (misbehavior_sender, _misbehavior_rx) = tokio::sync::mpsc::channel(1);

        let setup_data = InboundSetupData {
            address_book: address_book.clone(),
            block_download_peer_set: buffered_peer_set,
            block_verifier,
            mempool: buffered_mempool_service.clone(),
            state: state_service.clone(),
            latest_chain_tip,
            misbehavior_sender,
        };
        let r = setup_tx.send(setup_data);
        // We can't expect or unwrap because the returned Result does not implement Debug
        assert!(r.is_ok(), "unexpected setup channel send failure");

        inbound_service
    };

    let Ok(zebra_network::Response::Peers(first_result)) =
        inbound.clone().oneshot(zebra_network::Request::Peers).await
    else {
        panic!("result should match Ok(Peers(_))")
    };

    assert_eq!(
        first_result.len(),
        EXPECTED_NUM_RESULTS,
        "inbound service should respond with expected number of peer addresses",
    );

    for _ in 0..NUM_REQUESTS {
        let Ok(zebra_network::Response::Peers(peers)) =
            inbound.clone().oneshot(zebra_network::Request::Peers).await
        else {
            panic!("result should match Ok(Peers(_))")
        };

        assert_eq!(
            peers, first_result,
            "inbound service should return the same result for every Peers request until the refresh time",
        );
    }
}

/// Wait for verification results to enter the mempool before checking its exact inventory.
async fn wait_for_mempool_transaction(
    inbound: &Buffer<BoxService<Request, Response, BoxError>, Request>,
    transaction_id: UnminedTxId,
) -> Result<Response, BoxError> {
    timeout(Duration::from_secs(5), async {
        loop {
            let response = inbound
                .clone()
                .oneshot(Request::MempoolTransactionIds)
                .await?;
            if matches!(&response, Response::TransactionIds(ids) if ids == &[transaction_id]) {
                return Ok(response);
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the verified transaction must reach the mempool")
}

/// Setup a fake Zebra network stack, with fake peer set.
///
/// Adds some initial state blocks, and mempool transactions if `add_transactions` is true.
///
/// Uses a real block verifier, but a fake transaction verifier.
/// Does not run a block syncer task.
async fn setup(
    add_transactions: bool,
) -> (
    Buffer<
        BoxService<zebra_network::Request, zebra_network::Response, BoxError>,
        zebra_network::Request,
    >,
    Buffer<BoxService<mempool::Request, mempool::Response, BoxError>, mempool::Request>,
    Vec<Arc<Block>>,
    Vec<VerifiedUnminedTx>,
    MockService<
        transaction::MempoolRequest,
        transaction::MempoolResponse,
        PanicAssertion,
        TransactionError,
    >,
    MockService<Request, Response, PanicAssertion>,
    Buffer<BoxService<zebra_state::Request, zebra_state::Response, BoxError>, zebra_state::Request>,
    ChainTipChange,
    JoinHandle<Result<(), BlockGossipError>>,
    JoinHandle<Result<(), BoxError>>,
) {
    let _init_guard = zebra_test::init();

    let network = Mainnet;
    let consensus_config = ConsensusConfig::default();
    let state_config = StateConfig::ephemeral();
    let address_book = AddressBook::new(
        SocketAddr::from_str("0.0.0.0:0").unwrap(),
        &Mainnet,
        DEFAULT_MAX_CONNS_PER_IP,
        Span::none(),
    );
    let address_book = Arc::new(std::sync::Mutex::new(address_book));
    let (sync_status, mut recent_syncs) = SyncStatus::new();

    // UTXO verification doesn't matter for these tests.
    let (state, _read_only_state_service, latest_chain_tip, mut chain_tip_change) =
        zebra_state::init(
            state_config.clone(),
            &network,
            Height::MAX,
            ShieldedPoolFreezes::builtin(&network),
            0,
        )
        .await;

    let mut state_service = ServiceBuilder::new().buffer(1).service(state);

    // Download task panics and timeouts are propagated to the tests that use Groth16 verifiers.
    let (block_verifier, _transaction_verifier, _groth16_download_handle, _max_checkpoint_height) =
        zebra_consensus::router::init_test(
            consensus_config.clone(),
            &network,
            state_service.clone(),
        )
        .await;

    let mut peer_set = MockService::build()
        .with_max_request_delay(MAX_PEER_SET_REQUEST_DELAY)
        .for_unit_tests();
    let buffered_peer_set = Buffer::new(BoxService::new(peer_set.clone()), 10);

    let mock_tx_verifier = MockService::build().for_unit_tests();
    let buffered_tx_verifier = Buffer::new(BoxService::new(mock_tx_verifier.clone()), 10);

    let mut committed_blocks = Vec::new();

    // Push the genesis block to the state.
    // This must be done before creating the mempool to avoid `chain_tip_change`
    // returning "reset" which would clear the mempool.
    let genesis_block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES
        .zcash_deserialize_into()
        .unwrap();
    state_service
        .ready()
        .await
        .unwrap()
        .call(zebra_state::Request::CommitCheckpointVerifiedBlock(
            genesis_block.clone().into(),
        ))
        .await
        .unwrap();
    committed_blocks.push(genesis_block);

    // Wait for the chain tip update
    if let Err(timeout_error) = timeout(
        CHAIN_TIP_UPDATE_WAIT_LIMIT,
        chain_tip_change.wait_for_tip_change(),
    )
    .await
    .map(|change_result| change_result.expect("unexpected chain tip update failure"))
    {
        info!(
            timeout = ?humantime_seconds(CHAIN_TIP_UPDATE_WAIT_LIMIT),
            ?timeout_error,
            "timeout waiting for chain tip change after committing block"
        );
    }

    // Also push block 1.
    // Block one is a network upgrade and the mempool will be cleared at it,
    // let all our tests start after this event.
    let block_one: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into()
        .unwrap();
    state_service
        .clone()
        .oneshot(zebra_state::Request::CommitCheckpointVerifiedBlock(
            block_one.clone().into(),
        ))
        .await
        .unwrap();
    committed_blocks.push(block_one);

    // Don't wait for the chain tip update here, we wait for expect_request(AdvertiseBlock) below,
    // which is called by the gossip_best_tip_block_hashes task once the chain tip changes.

    let (misbehavior_tx, _misbehavior_rx) = tokio::sync::mpsc::channel(1);
    let (mut mempool_service, transaction_subscriber, _transaction_verified) = Mempool::new(
        &network,
        &MempoolConfig::default(),
        buffered_peer_set.clone(),
        state_service.clone(),
        buffered_tx_verifier.clone(),
        sync_status.clone(),
        latest_chain_tip.clone(),
        chain_tip_change.clone(),
        misbehavior_tx,
    );
    mempool_service.skip_tip_age_check();

    // Pretend we're close to tip
    SyncStatus::sync_close_to_tip(&mut recent_syncs);

    let submitblock_channel = SubmitBlockChannel::new();
    let sync_gossip_task_handle = tokio::spawn(
        sync::gossip_best_tip_block_hashes(
            sync_status.clone(),
            chain_tip_change.clone(),
            peer_set.clone(),
            Some(submitblock_channel.receiver()),
        )
        .in_current_span(),
    );

    let tx_gossip_task_handle = tokio::spawn(gossip_mempool_transaction_id(
        transaction_subscriber.subscribe(),
        peer_set.clone(),
    ));

    // Make sure there is an additional request broadcasting the
    // committed blocks to peers.
    //
    // (The genesis block gets skipped, because block 1 is committed before the task is spawned.)
    for block in committed_blocks.iter().skip(1) {
        peer_set
            .expect_request(Request::AdvertiseBlock(block.hash(), None))
            .await
            .respond(Response::Nil);
    }

    // Enable the mempool
    // Note: this needs to be done after the mock peer set service has received the AdvertiseBlock
    // request to ensure that the call to `last_tip_change` returns the chain tip block for block_one
    // and not the genesis block, or else the transactions from the genesis block will be added to
    // the mempool storage's rejection list and tests will fail.
    mempool_service.enable(&mut recent_syncs).await;

    // Add transactions to the mempool, skipping verification and broadcast
    let mut added_transactions = Vec::new();
    if add_transactions {
        added_transactions.extend(add_some_stuff_to_mempool(&mut mempool_service, network));
    }

    let mempool_service = BoxService::new(mempool_service);
    let mempool_service = ServiceBuilder::new().buffer(1).service(mempool_service);

    let (setup_tx, setup_rx) = oneshot::channel();

    let inbound_service = ServiceBuilder::new()
        .load_shed()
        .service(Inbound::new(MAX_INBOUND_CONCURRENCY, setup_rx));
    let inbound_service = BoxService::new(inbound_service);
    let inbound_service = ServiceBuilder::new().buffer(1).service(inbound_service);

    let (misbehavior_sender, _misbehavior_rx) = tokio::sync::mpsc::channel(1);
    let setup_data = InboundSetupData {
        address_book,
        block_download_peer_set: buffered_peer_set,
        block_verifier,
        mempool: mempool_service.clone(),
        state: state_service.clone(),
        latest_chain_tip,
        misbehavior_sender,
    };
    let r = setup_tx.send(setup_data);
    // We can't expect or unwrap because the returned Result does not implement Debug
    assert!(r.is_ok(), "unexpected setup channel send failure");

    (
        inbound_service,
        mempool_service,
        committed_blocks,
        added_transactions,
        mock_tx_verifier,
        peer_set,
        state_service,
        chain_tip_change,
        sync_gossip_task_handle,
        tx_gossip_task_handle,
    )
}

/// Manually add a transaction to the mempool storage.
///
/// Skips some mempool functionality, like transaction verification and peer broadcasts.
fn add_some_stuff_to_mempool(
    mempool_service: &mut Mempool,
    network: Network,
) -> Vec<VerifiedUnminedTx> {
    // get the last transaction from the Zcash blockchain.
    let last_transaction = network
        .unmined_transactions_in_blocks(..=10)
        .last()
        .unwrap();

    // Insert the last transaction into the mempool storage.
    mempool_service
        .storage()
        .insert(last_transaction.clone(), Vec::new(), None)
        .unwrap();

    vec![last_transaction]
}

/// The semantic block verifier type the [`Inbound`] service is wired with in production.
///
/// The concrete service inside the [`BoxService`] is a
/// [`zebra_consensus::router::BlockVerifierRouter`], so its error type is
/// [`RouterError`] — a bare [`VerifyBlockError`] never escapes this stack, it only
/// ever appears nested inside [`RouterError::Block`].
type SemanticBlockVerifierStub = Buffer<
    BoxService<zebra_consensus::Request, zebra_chain::block::Hash, RouterError>,
    zebra_consensus::Request,
>;

/// Wires up an [`Inbound`] service with a stub semantic block verifier, using the same
/// service types as production, and returns the misbehaviour report receiver.
///
/// Unlike the other tests in this module, the returned receiver is *retained* by the
/// caller, so misbehaviour reports emitted by the gossiped block download cleanup loop
/// can be asserted on. See `GHSA-8hh2-hrf2-cqf4`.
async fn setup_gossiped_block_misbehavior(
    block_verifier: SemanticBlockVerifierStub,
) -> (
    Inbound,
    MockService<Request, Response, PanicAssertion>,
    tokio::sync::mpsc::Receiver<MisbehaviorReport>,
) {
    let network = Mainnet;
    let state_config = StateConfig::ephemeral();

    // An empty state, so gossiped blocks are always unknown, and the lookahead limit is
    // measured from the genesis height.
    let (state, _read_only_state_service, latest_chain_tip, _chain_tip_change) = zebra_state::init(
        state_config,
        &network,
        Height::MAX,
        ShieldedPoolFreezes::builtin(&network),
        0,
    )
    .await;
    let state_service = ServiceBuilder::new().buffer(1).service(state);

    setup_gossiped_block_misbehavior_with_state(block_verifier, state_service, latest_chain_tip)
        .await
}

/// The buffered state service type the [`Inbound`] service is wired with in production.
type StateService =
    Buffer<BoxService<zebra_state::Request, zebra_state::Response, BoxError>, zebra_state::Request>;

/// Like [`setup_gossiped_block_misbehavior`], but with the given `state` and `latest_chain_tip`, so
/// a test can pre-populate the state, or report a chain tip of its choosing.
async fn setup_gossiped_block_misbehavior_with_state(
    block_verifier: SemanticBlockVerifierStub,
    state_service: StateService,
    latest_chain_tip: LatestChainTip,
) -> (
    Inbound,
    MockService<Request, Response, PanicAssertion>,
    tokio::sync::mpsc::Receiver<MisbehaviorReport>,
) {
    let (inbound, peer_set, _mempool, misbehavior_rx) =
        setup_with_mock_mempool(block_verifier, state_service, latest_chain_tip).await;

    (inbound, peer_set, misbehavior_rx)
}

/// Like [`setup_gossiped_block_misbehavior_with_state`], and also returns the mock mempool, so a
/// test can answer the [`Inbound`] service's mempool requests.
async fn setup_with_mock_mempool(
    block_verifier: SemanticBlockVerifierStub,
    state_service: StateService,
    latest_chain_tip: LatestChainTip,
) -> (
    Inbound,
    MockService<Request, Response, PanicAssertion>,
    MockService<mempool::Request, mempool::Response, PanicAssertion>,
    tokio::sync::mpsc::Receiver<MisbehaviorReport>,
) {
    let network = Mainnet;

    let address_book = AddressBook::new(
        SocketAddr::from_str("0.0.0.0:0").unwrap(),
        &network,
        DEFAULT_MAX_CONNS_PER_IP,
        Span::none(),
    );
    let address_book = Arc::new(std::sync::Mutex::new(address_book));

    let peer_set = MockService::build()
        .with_max_request_delay(MAX_PEER_SET_REQUEST_DELAY)
        .for_unit_tests();
    let buffered_peer_set = Buffer::new(BoxService::new(peer_set.clone()), 10);

    let mempool_service: MockService<mempool::Request, mempool::Response, PanicAssertion> =
        MockService::build().for_unit_tests();
    let buffered_mempool = Buffer::new(BoxService::new(mempool_service.clone()), 10);

    let (setup_tx, setup_rx) = oneshot::channel();

    // The `Inbound` service is used directly, without a `Buffer` or `load_shed` wrapper,
    // so the test can drive `poll_ready()` — and therefore the download cleanup loop —
    // deterministically.
    let inbound = Inbound::new(MAX_INBOUND_CONCURRENCY, setup_rx);

    let (misbehavior_sender, misbehavior_rx) = tokio::sync::mpsc::channel(10);

    let setup_data = InboundSetupData {
        address_book,
        block_download_peer_set: buffered_peer_set,
        block_verifier,
        mempool: buffered_mempool,
        state: state_service,
        latest_chain_tip,
        misbehavior_sender,
    };
    let r = setup_tx.send(setup_data);
    // We can't expect or unwrap because the returned Result does not implement Debug.
    assert!(r.is_ok(), "unexpected setup channel send failure");

    (inbound, peer_set, mempool_service, misbehavior_rx)
}

/// Drain completed downloads before checking their misbehaviour reports.
///
/// Once the stream is empty, its synchronous cleanup cannot emit any more reports.
async fn poll_for_misbehavior_report(
    inbound: &mut Inbound,
    misbehavior_rx: &mut tokio::sync::mpsc::Receiver<MisbehaviorReport>,
) -> Option<MisbehaviorReport> {
    timeout(
        Duration::from_secs(3),
        std::future::poll_fn(|cx| {
            futures::ready!(inbound.poll_ready(cx))
                .expect("the initialized inbound service must remain ready");
            let Setup::Initialized {
                block_downloads, ..
            } = &inbound.setup
            else {
                panic!("the inbound service must be initialized after serving the block");
            };

            if block_downloads.size_hint() == (0, Some(0)) {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        }),
    )
    .await
    .expect("the served block download must finish");

    let report = misbehavior_rx.try_recv().ok();
    if let Some(report) = &report {
        assert!(
            report.reason.starts_with("invalid gossiped block: "),
            "misbehaviour reports must explain why the peer was scored, got: {:?}",
            report.reason,
        );
    }
    report
}

/// Sends the gossiped block advertisement, and serves the block to the download task.
///
/// The advertisement is attributed to `advertiser`, and the `Blocks` response to
/// `serving_peer` — the address a misbehaviour report is attached to.
async fn advertise_and_serve_block(
    inbound: &mut Inbound,
    peer_set: &mut MockService<Request, Response, PanicAssertion>,
    block: Arc<Block>,
    advertiser: PeerSocketAddr,
    serving_peer: PeerSocketAddr,
) -> Result<(), BoxError> {
    let hash = block.hash();

    let response = inbound
        .ready()
        .await?
        .call(Request::AdvertiseBlock(hash, Some(advertiser)))
        .await?;
    assert_eq!(
        response,
        Response::Nil,
        "`AdvertiseBlock` requests should always respond `Ok(Nil)`",
    );

    peer_set
        .expect_request(Request::BlockDownload {
            hash,
            advertiser: Some(advertiser),
        })
        .await
        .respond(Response::Blocks(vec![Available((
            block,
            Some(serving_peer),
        ))]));

    Ok(())
}

/// The [`RouterError`] served by the misbehaving stub verifier: a misbehaviour-scoring
/// consensus failure, wrapped exactly like the router wraps it.
fn invalid_gossiped_block_router_error() -> RouterError {
    RouterError::Block {
        source: Box::new(VerifyBlockError::Subsidy(
            zebra_chain::parameters::subsidy::SubsidyError::NoCoinbase,
        )),
    }
}

/// A peer that serves a consensus-invalid gossiped block must have its misbehaviour score
/// raised.
///
/// The production inbound block verifier is a `BlockVerifierRouter`, so a failed
/// verification is boxed as a [`RouterError`]. The cleanup loop in `Inbound::poll_ready()`
/// downcast the boxed error to [`VerifyBlockError`] instead, and `Box<dyn Error>::downcast`
/// is an exact `TypeId` match, so the downcast always failed and no peer was ever scored
/// for serving an invalid gossiped block.
///
/// Note that this test *retains* the misbehaviour receiver. Every other test in this module
/// drops it, which is why the bug went unnoticed.
///
/// Regression test for `GHSA-8hh2-hrf2-cqf4`.
#[tokio::test(flavor = "multi_thread")]
async fn gossiped_block_router_error_scores_serving_peer() -> Result<(), BoxError> {
    let _init_guard = zebra_test::init();

    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES.zcash_deserialize_into()?;
    let peer = PeerSocketAddr::from(([192, 168, 180, 9], 10_000));

    // Derive the expected score, so the test tracks scoring policy changes. If the sample
    // error's score ever drops to zero, the guard fails loudly instead of the report
    // assertion becoming vacuous.
    let expected_score = invalid_gossiped_block_router_error().misbehavior_score();
    assert_ne!(
        expected_score, 0,
        "the test error must have a non-zero misbehaviour score",
    );

    let block_verifier = Buffer::new(
        BoxService::new(tower::service_fn(|_req: zebra_consensus::Request| async {
            Err::<zebra_chain::block::Hash, RouterError>(invalid_gossiped_block_router_error())
        })),
        10,
    );

    let (mut inbound, mut peer_set, mut misbehavior_rx) =
        setup_gossiped_block_misbehavior(block_verifier).await;

    advertise_and_serve_block(&mut inbound, &mut peer_set, block, peer, peer).await?;

    let report = poll_for_misbehavior_report(&mut inbound, &mut misbehavior_rx).await;

    assert_eq!(
        report.as_ref().map(|report| (report.addr, report.score)),
        Some((peer, expected_score)),
        "a peer that serves a consensus-invalid gossiped block must be reported for misbehaviour",
    );

    Ok(())
}

/// The misbehaviour report is attached to the peer that served the invalid block, not to
/// the advertiser that announced it: the download task takes the reported address from the
/// `Blocks` response, which is set by the connection that actually delivered the bytes.
#[tokio::test(flavor = "multi_thread")]
async fn gossiped_block_scores_serving_peer_not_advertiser() -> Result<(), BoxError> {
    let _init_guard = zebra_test::init();

    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES.zcash_deserialize_into()?;
    let advertiser = PeerSocketAddr::from(([192, 168, 180, 12], 10_000));
    let serving_peer = PeerSocketAddr::from(([192, 168, 180, 13], 10_000));

    let expected_score = invalid_gossiped_block_router_error().misbehavior_score();
    assert_ne!(
        expected_score, 0,
        "the test error must have a non-zero misbehaviour score",
    );

    let block_verifier = Buffer::new(
        BoxService::new(tower::service_fn(|_req: zebra_consensus::Request| async {
            Err::<zebra_chain::block::Hash, RouterError>(invalid_gossiped_block_router_error())
        })),
        10,
    );

    let (mut inbound, mut peer_set, mut misbehavior_rx) =
        setup_gossiped_block_misbehavior(block_verifier).await;

    advertise_and_serve_block(&mut inbound, &mut peer_set, block, advertiser, serving_peer).await?;

    let report = poll_for_misbehavior_report(&mut inbound, &mut misbehavior_rx).await;

    assert_eq!(
        report.as_ref().map(|report| (report.addr, report.score)),
        Some((serving_peer, expected_score)),
        "the peer that served the invalid block must be scored, not the advertiser",
    );
    assert_eq!(
        misbehavior_rx.try_recv().ok(),
        None,
        "no other peer may be reported for this download",
    );

    Ok(())
}

/// A verification failure that is not peer misbehaviour must not raise any score.
///
/// Guards against over-banning after the `GHSA-8hh2-hrf2-cqf4` fix: only errors whose
/// `misbehavior_score()` is non-zero may be reported.
#[tokio::test(flavor = "multi_thread")]
async fn gossiped_block_benign_router_error_does_not_score_serving_peer() -> Result<(), BoxError> {
    let _init_guard = zebra_test::init();

    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES.zcash_deserialize_into()?;
    let peer = PeerSocketAddr::from(([192, 168, 180, 10], 10_000));

    // `VerifyBlockError::ValidateProposal` has a misbehaviour score of zero.
    let block_verifier = Buffer::new(
        BoxService::new(tower::service_fn(|_req: zebra_consensus::Request| async {
            Err::<zebra_chain::block::Hash, RouterError>(RouterError::Block {
                source: Box::new(VerifyBlockError::ValidateProposal(
                    "not peer misbehaviour".into(),
                )),
            })
        })),
        10,
    );

    let (mut inbound, mut peer_set, mut misbehavior_rx) =
        setup_gossiped_block_misbehavior(block_verifier).await;

    advertise_and_serve_block(&mut inbound, &mut peer_set, block, peer, peer).await?;

    let report = poll_for_misbehavior_report(&mut inbound, &mut misbehavior_rx).await;

    assert_eq!(
        report, None,
        "a verification failure with a zero misbehaviour score must not be reported",
    );

    Ok(())
}

/// A block verification timeout must not raise the serving peer's misbehaviour score.
///
/// The inbound verifier is wrapped in a tower [`tower::timeout::Timeout`], so a slow
/// verification produces a boxed `tower::timeout::error::Elapsed`, not a [`RouterError`].
/// That is a local failure, not evidence that the peer misbehaved.
///
/// Negative control for `GHSA-8hh2-hrf2-cqf4`.
#[tokio::test]
async fn gossiped_block_verify_timeout_does_not_score_serving_peer() -> Result<(), BoxError> {
    let _init_guard = zebra_test::init();

    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES.zcash_deserialize_into()?;
    let peer = PeerSocketAddr::from(([192, 168, 180, 11], 10_000));

    // Signals that the download task has reached the verifier, and is now parked inside
    // the `Timeout` layer.
    let (verifier_called_tx, mut verifier_called_rx) = tokio::sync::mpsc::channel(1);

    let block_verifier = Buffer::new(
        BoxService::new(tower::service_fn(move |_req: zebra_consensus::Request| {
            let verifier_called_tx = verifier_called_tx.clone();
            async move {
                let _ = verifier_called_tx.send(()).await;
                std::future::pending::<Result<zebra_chain::block::Hash, RouterError>>().await
            }
        })),
        10,
    );

    let (mut inbound, mut peer_set, mut misbehavior_rx) =
        setup_gossiped_block_misbehavior(block_verifier).await;

    advertise_and_serve_block(&mut inbound, &mut peer_set, block.clone(), peer, peer).await?;

    verifier_called_rx
        .recv()
        .await
        .expect("the download task should reach the block verifier");

    // Fast-forward past the verification timeout, so tower's `Timeout` layer produces a
    // real `Elapsed` error at exactly the position a `RouterError` would appear.
    tokio::time::pause();
    tokio::time::advance(BLOCK_VERIFY_TIMEOUT + Duration::from_secs(1)).await;
    tokio::time::resume();

    let report = poll_for_misbehavior_report(&mut inbound, &mut misbehavior_rx).await;

    assert_eq!(
        report, None,
        "a block verification timeout must not be reported as peer misbehaviour",
    );

    // Make sure the assertion above isn't vacuous: the timed-out download must actually
    // have been drained by the cleanup loop. If it were still in flight, the per-IP and
    // per-hash caps would drop this second advertisement, and no `BlockDownload` request
    // would reach the peer set.
    advertise_and_serve_block(&mut inbound, &mut peer_set, block, peer, peer).await?;

    Ok(())
}

/// A real state holding the mainnet genesis block and block 1, with its linked chain tip at height 1.
///
/// The height limit tests gossip block 2's header, so the download task can look up block 1 as its
/// parent, and use its height to decide whether the body's claimed height was rewritten.
async fn state_holding_genesis_and_block_1() -> (StateService, LatestChainTip) {
    let blocks: [&[u8]; 2] = [
        &zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES,
        &zebra_test::vectors::BLOCK_MAINNET_1_BYTES,
    ];
    let blocks = blocks.into_iter().map(|bytes| {
        bytes
            .zcash_deserialize_into::<Arc<Block>>()
            .expect("hard-coded block vector deserializes")
    });

    let (state, _read_only_state_service, latest_chain_tip, _chain_tip_change) =
        zebra_state::populated_state(blocks, &Mainnet).await;

    (state, latest_chain_tip)
}

/// A chain tip far enough past the reorg limit that a claimed height of 1 is behind the finalized
/// tip, without committing a hundred blocks to the state.
///
/// The state keeps holding block 1, exactly as it would if it had kept syncing, so the download task
/// can still prove a rewritten height against it. Tests keep the returned sender alive for their whole
/// run, so the tip is fixed while they run.
fn far_ahead_chain_tip() -> (ChainTipSender, LatestChainTip) {
    let tip_block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_982681_BYTES
        .zcash_deserialize_into()
        .expect("hard-coded block vector deserializes");
    assert!(
        tip_block
            .coinbase_height()
            .expect("block vector has a height")
            > Height(zebra_state::MAX_BLOCK_REORG_HEIGHT + 1),
        "the fake tip must put height 1 behind the reorg limit"
    );

    let (chain_tip_sender, latest_chain_tip, _chain_tip_change) = ChainTipSender::new(
        ChainTipBlock::from(CheckpointVerifiedBlock::from(tip_block)),
        &Mainnet,
    );

    (chain_tip_sender, latest_chain_tip)
}

/// A stub semantic block verifier that records every request on the returned channel, and fails it
/// with a benign error, so the height limit tests can check that a dropped block never reached it.
fn recording_block_verifier() -> (SemanticBlockVerifierStub, tokio::sync::mpsc::Receiver<()>) {
    let (verifier_called_tx, verifier_called_rx) = tokio::sync::mpsc::channel(1);

    let block_verifier = Buffer::new(
        BoxService::new(tower::service_fn(move |_req: zebra_consensus::Request| {
            let verifier_called_tx = verifier_called_tx.clone();
            async move {
                let _ = verifier_called_tx.try_send(());
                Err::<zebra_chain::block::Hash, RouterError>(RouterError::Block {
                    source: Box::new(VerifyBlockError::ValidateProposal(
                        "the height limit tests must drop blocks before verification".into(),
                    )),
                })
            }
        })),
        10,
    );

    (block_verifier, verifier_called_rx)
}

/// Block 2's header with `body`'s transactions: the hash and parent are block 2's, because the hash
/// covers only the header, but the coinbase claims `body`'s height.
///
/// This is the shape of the GHSA-4f6v-mj46-gxg3 attack, without reproducing the hash-preserving
/// coinbase rewrite itself.
fn block_2_header_with_body(body: &Block) -> Arc<Block> {
    let block_2: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_2_BYTES
        .zcash_deserialize_into()
        .expect("hard-coded block vector deserializes");

    let block = Arc::new(Block {
        header: block_2.header.clone(),
        transactions: body.transactions.clone(),
    });
    assert_eq!(
        block.hash(),
        block_2.hash(),
        "the block hash covers only the header"
    );
    assert_eq!(
        block.coinbase_height(),
        body.coinbase_height(),
        "the body must claim the height the downloader reads"
    );

    block
}

/// A peer that serves a gossiped block whose coinbase height was rewritten to fall behind the
/// finalized tip must have its misbehaviour score raised, when the parent Zebra holds proves the
/// rewrite.
///
/// The download task drops the block before it reaches the verifier, so the verifier can never score
/// the peer: the drop itself must carry the score through the cleanup loop in
/// `Inbound::poll_ready()`, like a verification failure does.
///
/// End-to-end regression test for `GHSA-4f6v-mj46-gxg3`; the download stream is unit tested in
/// `inbound::downloads::tests`.
#[tokio::test(flavor = "multi_thread")]
async fn gossiped_block_contradicted_behind_tip_height_scores_serving_peer() -> Result<(), BoxError>
{
    let _init_guard = zebra_test::init();

    let advertiser = PeerSocketAddr::from(([192, 168, 180, 14], 10_000));
    let serving_peer = PeerSocketAddr::from(([192, 168, 180, 15], 10_000));

    // Block 2's header with block 1's body: the coinbase claims height 1, but we hold block 1 as
    // the parent, so the body's real height is 2.
    let block_1: Arc<Block> =
        zebra_test::vectors::BLOCK_MAINNET_1_BYTES.zcash_deserialize_into()?;
    let block = block_2_header_with_body(&block_1);

    // Derive the expected score, so the test tracks scoring policy changes.
    let expected_score = HeightLimitError::BehindTip {
        height: Height(1),
        hash: block.hash(),
    }
    .misbehavior_score();
    assert_ne!(
        expected_score, 0,
        "a parent-proven rewritten height must have a non-zero misbehaviour score",
    );

    let (state, _linked_chain_tip) = state_holding_genesis_and_block_1().await;
    let (_chain_tip_sender, latest_chain_tip) = far_ahead_chain_tip();
    let (block_verifier, mut verifier_called_rx) = recording_block_verifier();

    let (mut inbound, mut peer_set, mut misbehavior_rx) =
        setup_gossiped_block_misbehavior_with_state(block_verifier, state, latest_chain_tip).await;

    advertise_and_serve_block(&mut inbound, &mut peer_set, block, advertiser, serving_peer).await?;

    let report = poll_for_misbehavior_report(&mut inbound, &mut misbehavior_rx).await;

    assert_eq!(
        report.as_ref().map(|report| (report.addr, report.score)),
        Some((serving_peer, expected_score)),
        "the peer that served a parent-proven rewritten height must be reported for misbehaviour",
    );
    assert!(
        report.as_ref().is_some_and(|report| report
            .reason
            .starts_with("invalid gossiped block: parent header contradicts coinbase height: ")),
        "the reason must say the parent proved the height was rewritten, got: {report:?}",
    );
    assert_eq!(
        misbehavior_rx.try_recv().ok(),
        None,
        "no other peer may be reported for this download",
    );
    assert!(
        verifier_called_rx.try_recv().is_err(),
        "a block behind the finalized tip must be dropped before consensus validation",
    );

    Ok(())
}

/// The far-ahead sibling of the test above: a coinbase height rewritten past the lookahead limit is
/// scored too, when the parent Zebra holds proves the rewrite.
///
/// Here the state's own chain tip is used, at height 1: a genuine block whose parent we hold is at
/// most one above the tip, so a held parent is proof that a far-ahead height was rewritten.
#[tokio::test(flavor = "multi_thread")]
async fn gossiped_block_contradicted_far_ahead_height_scores_serving_peer() -> Result<(), BoxError>
{
    let _init_guard = zebra_test::init();

    let advertiser = PeerSocketAddr::from(([192, 168, 180, 16], 10_000));
    let serving_peer = PeerSocketAddr::from(([192, 168, 180, 17], 10_000));

    // Block 2's header with a body from far above the lookahead limit.
    let high_block: Arc<Block> =
        zebra_test::vectors::BLOCK_MAINNET_982681_BYTES.zcash_deserialize_into()?;
    let claimed_height = high_block
        .coinbase_height()
        .expect("block vector has a height");
    let block = block_2_header_with_body(&high_block);

    let expected_score = HeightLimitError::AboveLookahead {
        height: claimed_height,
        hash: block.hash(),
    }
    .misbehavior_score();
    assert_ne!(
        expected_score, 0,
        "a parent-proven rewritten height must have a non-zero misbehaviour score",
    );

    let (state, latest_chain_tip) = state_holding_genesis_and_block_1().await;
    let (block_verifier, mut verifier_called_rx) = recording_block_verifier();

    let (mut inbound, mut peer_set, mut misbehavior_rx) =
        setup_gossiped_block_misbehavior_with_state(block_verifier, state, latest_chain_tip).await;

    advertise_and_serve_block(&mut inbound, &mut peer_set, block, advertiser, serving_peer).await?;

    let report = poll_for_misbehavior_report(&mut inbound, &mut misbehavior_rx).await;

    assert_eq!(
        report.as_ref().map(|report| (report.addr, report.score)),
        Some((serving_peer, expected_score)),
        "the peer that served a parent-proven rewritten height must be reported for misbehaviour",
    );
    assert!(
        report.as_ref().is_some_and(|report| report
            .reason
            .starts_with("invalid gossiped block: parent header contradicts coinbase height: ")),
        "the reason must say the parent proved the height was rewritten, got: {report:?}",
    );
    assert!(
        verifier_called_rx.try_recv().is_err(),
        "a block above the lookahead limit must be dropped before consensus validation",
    );

    Ok(())
}

/// A peer that serves an authentic block from behind the finalized tip must not be scored.
///
/// The block is still dropped, but its height agrees with the parent we hold, so there is no proof of
/// misbehaviour. Negative control for `GHSA-4f6v-mj46-gxg3`: guards against banning honest peers
/// that serve genuinely old blocks.
#[tokio::test(flavor = "multi_thread")]
async fn gossiped_block_genuinely_behind_tip_does_not_score_serving_peer() -> Result<(), BoxError> {
    let _init_guard = zebra_test::init();

    let peer = PeerSocketAddr::from(([192, 168, 180, 18], 10_000));

    // Block 2 as mined: its coinbase claims height 2, and we hold its parent, block 1.
    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_2_BYTES.zcash_deserialize_into()?;

    let (state, _linked_chain_tip) = state_holding_genesis_and_block_1().await;
    let (_chain_tip_sender, latest_chain_tip) = far_ahead_chain_tip();
    let (block_verifier, mut verifier_called_rx) = recording_block_verifier();

    let (mut inbound, mut peer_set, mut misbehavior_rx) =
        setup_gossiped_block_misbehavior_with_state(block_verifier, state, latest_chain_tip).await;

    advertise_and_serve_block(&mut inbound, &mut peer_set, block, peer, peer).await?;

    let report = poll_for_misbehavior_report(&mut inbound, &mut misbehavior_rx).await;

    assert_eq!(
        report, None,
        "an authentic block behind the finalized tip must not be reported as peer misbehaviour",
    );
    assert!(
        verifier_called_rx.try_recv().is_err(),
        "a block behind the finalized tip must be dropped before consensus validation",
    );

    Ok(())
}

/// Compact reconstruction screens the header before querying the mempool, matches transactions by
/// their witnessed IDs, and authenticates the reconstructed block's commitments.
#[tokio::test(flavor = "multi_thread")]
async fn compact_reconstruction_screening_and_authentication() -> Result<(), BoxError> {
    use zebra_chain::{
        block::{self, ChainHistoryBlockTxAuthCommitmentHash},
        parameters::{testnet::ConfiguredActivationHeights, NetworkUpgrade},
        serialization::ZcashSerialize,
        transaction::{LockTime, Transaction},
        transparent,
    };
    use zebra_network::compact::{BlockTransactions, CompactBlock};
    use zebra_state::{ReadRequest, ReadResponse};

    let _init_guard = zebra_test::init();
    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            canopy: Some(1),
            nu5: Some(1),
            ..Default::default()
        }
        .into(),
    );
    let (state, read, latest_chain_tip, _tip_changes) = zebra_state::init(
        StateConfig::ephemeral(),
        &network,
        Height(0),
        ShieldedPoolFreezes::builtin(&network),
        0,
    )
    .await;
    let state = Buffer::new(state, 10);
    let genesis = block::genesis::regtest_genesis_block();
    state
        .clone()
        .oneshot(zebra_state::Request::CommitCheckpointVerifiedBlock(
            genesis.clone().into(),
        ))
        .await?;
    let ReadResponse::ChainInfo(info) = read.clone().oneshot(ReadRequest::ChainInfo).await? else {
        panic!("chain-info request must return chain info");
    };
    let coinbase = |height| {
        Arc::new(Transaction::test_v5(
            NetworkUpgrade::Nu5,
            vec![transparent::Input::Coinbase {
                height,
                data: vec![0],
                sequence: u32::MAX,
            }],
            vec![transparent::Output::new(
                Amount::try_from(1).unwrap(),
                transparent::Script::new(&[0x51]),
            )],
            LockTime::unlocked(),
            height,
        ))
    };
    let mut block =
        zebra_test::vectors::BLOCK_MAINNET_1687107_BYTES.zcash_deserialize_into::<Block>()?;
    let transaction = block
        .transactions
        .iter()
        .find(|tx| tx.version() == 5 && tx.has_shielded_data())
        .unwrap()
        .clone();
    block.transactions = vec![coinbase(Height(1)), transaction.clone()];
    let header = Arc::make_mut(&mut block.header);
    header.previous_block_hash = genesis.hash();
    header.difficulty_threshold = info.expected_difficulty;
    header.time = info.cur_time.into();
    header.merkle_root = block.transactions.iter().map(|tx| tx.hash()).collect();
    Arc::make_mut(&mut block.header).commitment_bytes =
        <[u8; 32]>::from(ChainHistoryBlockTxAuthCommitmentHash::from_commitments(
            &info
                .chain_history_root
                .unwrap_or(block::CHAIN_HISTORY_ACTIVATION_RESERVED.into()),
            &block.auth_data_root(),
        ))
        .into();
    let block = Arc::new(block);
    let compact = Arc::new(CompactBlock::from_block(&block, 7)?);

    let mut bytes = transaction.zcash_serialize_to_vec()?;
    let signature_byte = bytes.len() - 1 - usize::from(transaction.orchard_bundle().is_none());
    bytes[signature_byte] ^= 1;
    let wrong: UnminedTx = bytes.zcash_deserialize_into::<Arc<Transaction>>()?.into();
    let correct: UnminedTx = transaction.into();
    assert_eq!(correct.id.mined_id(), wrong.id.mined_id());
    assert_ne!(correct.id, wrong.id);

    let (block_verifier, mut verifier_called) = recording_block_verifier();
    let (inbound, mut peer_set, mut mempool, mut misbehavior) =
        setup_with_mock_mempool(block_verifier, state.clone(), latest_chain_tip).await;
    let mut inbound = inbound.with_compact_relay(network.clone(), read.clone());

    let mut malformed = (*compact).clone();
    malformed.prefilled.clear();
    let mut wrong_height = (*compact).clone();
    wrong_height.prefilled[0].1 = coinbase(Height(2));
    let mut wrong_parent = (*compact).clone();
    Arc::make_mut(&mut wrong_parent.header).previous_block_hash = block::Hash([0; 32]);
    let mut wrong_time = (*compact).clone();
    Arc::make_mut(&mut wrong_time.header).time = genesis.header.time;
    let mut wrong_difficulty = (*compact).clone();
    Arc::make_mut(&mut wrong_difficulty.header).difficulty_threshold =
        zebra_test::vectors::BLOCK_MAINNET_1687107_BYTES
            .zcash_deserialize_into::<Block>()?
            .header
            .difficulty_threshold;
    for compact in [
        malformed,
        wrong_height,
        wrong_parent,
        wrong_time,
        wrong_difficulty,
    ] {
        assert!(timeout(
            Duration::from_secs(5),
            inbound
                .ready()
                .await?
                .call(Request::CompactBlockTransactions(Arc::new(compact)),)
        )
        .await?
        .is_err());
    }
    mempool.expect_no_requests().await;
    assert_eq!(
        timeout(
            Duration::from_secs(5),
            inbound
                .ready()
                .await?
                .call(Request::CheckCompactHeader(compact.clone()))
        )
        .await??,
        Response::Nil,
    );
    mempool.expect_no_requests().await;

    let query = inbound
        .ready()
        .await?
        .call(Request::CompactBlockTransactions(compact.clone()));
    let serve = async {
        mempool
            .expect_request(mempool::Request::TransactionIds)
            .await
            .respond(mempool::Response::TransactionIds(HashSet::from([
                correct.id, wrong.id,
            ])));
        mempool
            .expect_request(mempool::Request::TransactionsById(HashSet::from([
                correct.id
            ])))
            .await
            .respond(mempool::Response::Transactions(vec![correct]));
    };
    let (response, ()) = timeout(Duration::from_secs(5), async {
        futures::join!(query, serve)
    })
    .await?;
    let Response::CompactBlockTransactions(candidates) = response? else {
        panic!("compact lookup must return candidates");
    };
    let reconstruction = compact.clone().reconstruct(candidates)?;
    assert!(reconstruction.missing_indexes().is_empty());
    let reconstructed = reconstruction.finish(BlockTransactions {
        block_hash: block.hash(),
        transactions: Vec::new(),
    })?;
    assert_eq!(reconstructed, block);

    let mut forged = (*block).clone();
    forged.transactions[1] = wrong.transaction;
    assert!(timeout(
        Duration::from_secs(5),
        inbound
            .ready()
            .await?
            .call(Request::CheckCompactBlock(Arc::new(forged)),)
    )
    .await?
    .is_err());

    // The coinbase bundle of a V7 coinbase transaction ([ZIP 248](https://zips.z.cash/zip-0248))
    // can state a height above the largest one that Zebra supports. That block has no height,
    // and it is refused before the check that needs one.
    {
        let nu8_network = Network::new_regtest(
            zebra_chain::parameters::testnet::ConfiguredActivationHeights {
                nu8: Some(10),
                ..Default::default()
            }
            .into(),
        );
        let above_max_height = Height(Height::MAX.0 + 1);
        let coinbase = Transaction::smallest_v7_coinbase(&nu8_network, above_max_height)?;
        assert!(coinbase.is_coinbase());

        let mut no_height = (*block).clone();
        no_height.transactions = vec![Arc::new(coinbase)];
        Arc::make_mut(&mut no_height.header).merkle_root =
            no_height.transactions.iter().map(|tx| tx.hash()).collect();
        assert_eq!(no_height.coinbase_height(), None);

        let error = timeout(
            Duration::from_secs(5),
            inbound
                .ready()
                .await?
                .call(Request::CheckCompactBlock(Arc::new(no_height))),
        )
        .await?
        .expect_err("a block without a height is refused");
        assert!(
            error.to_string().contains("missing block height"),
            "{error}"
        );
    }

    // Header screening fails fast while the compact checks are busy, but the later checks of a
    // block that the block downloader admitted wait for a permit.
    let busy = inbound
        .compact_checks
        .clone()
        .acquire_many_owned(u32::try_from(inbound.compact_checks.available_permits())?)
        .await?;
    assert!(timeout(
        Duration::from_secs(5),
        inbound
            .ready()
            .await?
            .call(Request::CheckCompactHeader(compact.clone()))
    )
    .await?
    .is_err());
    let check = inbound
        .ready()
        .await?
        .call(Request::CheckCompactBlock(reconstructed));
    tokio::pin!(check);
    assert!(
        timeout(Duration::from_millis(500), &mut check)
            .await
            .is_err(),
        "the check waits for a permit"
    );
    drop(busy);
    assert_eq!(
        timeout(Duration::from_secs(5), check).await??,
        Response::Nil
    );
    assert!(matches!(
        read.oneshot(ReadRequest::Block(block.hash().into()))
            .await?,
        ReadResponse::Block(None)
    ));
    assert!(verifier_called.try_recv().is_err());
    assert!(misbehavior.try_recv().is_err());
    mempool.expect_no_requests().await;
    peer_set.expect_no_requests().await;
    Ok(())
}

#[test]
fn compact_header_screening_checks_proof_of_work_and_shape() {
    let block = zebra_test::vectors::BLOCK_MAINNET_1687107_BYTES
        .zcash_deserialize_into::<Block>()
        .unwrap();
    let mut compact = zebra_network::compact::CompactBlock::from_block(&block, 0).unwrap();
    assert!(super::super::screen_compact_header(&compact, &Mainnet).is_ok());
    Arc::make_mut(&mut compact.header).solution =
        zebra_chain::work::equihash::Solution::Regtest([0; 36]);
    assert!(super::super::screen_compact_header(&compact, &Mainnet).is_err());
    let network = Network::new_regtest(
        zebra_chain::parameters::testnet::ConfiguredActivationHeights {
            canopy: Some(1),
            nu5: Some(1),
            ..Default::default()
        }
        .into(),
    );
    assert!(super::super::screen_compact_header(&compact, &network).is_ok());
    compact.prefilled[0].0 = 1;
    assert!(super::super::screen_compact_header(&compact, &network).is_err());
}

/// Compact header screening reads the height of a V7 coinbase transaction ([ZIP 248]) from its
/// coinbase bundle. A coinbase bundle that states a height above the largest one that Zebra
/// supports gives the announcement no height.
///
/// [ZIP 248]: https://zips.z.cash/zip-0248
#[test]
fn compact_header_screening_reads_the_height_of_a_v7_coinbase() {
    use zebra_chain::{
        amount::Amount,
        block::{genesis::regtest_genesis_block, Height},
        parameters::testnet::ConfiguredActivationHeights,
        transaction::{Transaction, TransparentSigningKey, V7Coinbase},
    };

    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            nu8: Some(10),
            ..Default::default()
        }
        .into(),
    );
    // Regtest checks no proof of work, so the genesis block's header is valid at any height.
    let compact_with = |coinbase: Transaction| {
        let block = Block {
            header: regtest_genesis_block().header.clone(),
            transactions: vec![Arc::new(coinbase)],
        };
        zebra_network::compact::CompactBlock::from_block(&block, 0).unwrap()
    };

    let subsidy = Amount::try_from(1_000).unwrap();
    let built = Transaction::v7_coinbase(
        &network,
        &V7Coinbase {
            height: Height(10),
            block_subsidy: subsidy,
            transparent_outputs: vec![(
                TransparentSigningKey::random().address(network.kind()),
                subsidy,
            )],
            ..Default::default()
        },
    )
    .unwrap();
    let smallest = |height| Transaction::smallest_v7_coinbase(&network, height).unwrap();
    let above_max_height = Height(Height::MAX.0 + 1);

    for (name, coinbase, expected) in [
        ("a built V7 coinbase", built, Ok(Height(10))),
        (
            "the smallest V7 coinbase",
            smallest(Height(11)),
            Ok(Height(11)),
        ),
        (
            "a V7 coinbase above the largest supported height",
            smallest(above_max_height),
            Err("compact coinbase has no height".to_string()),
        ),
    ] {
        assert!(coinbase.inputs().is_empty(), "{name}");

        assert_eq!(
            super::super::screen_compact_header(&compact_with(coinbase), &network)
                .map_err(|error| error.to_string()),
            expected,
            "{name}"
        );
    }
}

/// Until its setup is done, the inbound service fails the compact relay requests of a
/// connection, which would take `Nil` as a passed check or an admitted download. It still
/// ignores a peer's other requests.
#[tokio::test]
async fn compact_requests_fail_during_setup() -> Result<(), BoxError> {
    let _init_guard = zebra_test::init();

    let (_setup_tx, setup_rx) = oneshot::channel();
    let mut inbound = Inbound::new(MAX_INBOUND_CONCURRENCY, setup_rx);

    let block: Arc<Block> =
        zebra_test::vectors::BLOCK_MAINNET_1687108_BYTES.zcash_deserialize_into()?;
    let compact = Arc::new(zebra_network::compact::CompactBlock::from_block(&block, 1)?);
    for request in [
        zebra_network::Request::CheckCompactHeader(compact.clone()),
        zebra_network::Request::CompactBlockTransactions(compact),
        zebra_network::Request::CheckCompactBlock(block.clone()),
        zebra_network::Request::AdvertiseCompactBlock(block.hash(), None),
    ] {
        let name = request.to_string();
        assert!(
            inbound.ready().await?.call(request).await.is_err(),
            "{name} fails during setup"
        );
    }

    assert_eq!(
        inbound
            .ready()
            .await?
            .call(zebra_network::Request::Peers)
            .await?,
        zebra_network::Response::Nil
    );

    Ok(())
}

/// A stub semantic block verifier that fails every block with `error()`, and records each request
/// on the returned channel, so a test can check that a block reached it.
fn failing_block_verifier(
    error: fn() -> RouterError,
) -> (SemanticBlockVerifierStub, tokio::sync::mpsc::Receiver<()>) {
    let (verifier_called_tx, verifier_called_rx) = tokio::sync::mpsc::channel(1);

    let block_verifier = Buffer::new(
        BoxService::new(tower::service_fn(move |_req: zebra_consensus::Request| {
            let _ = verifier_called_tx.try_send(());
            async move { Err::<zebra_chain::block::Hash, RouterError>(error()) }
        })),
        10,
    );

    (block_verifier, verifier_called_rx)
}

/// A Regtest network where NU5 is active from height 1, so the blocks after genesis commit to their
/// authorizing data.
fn regtest_with_nu5() -> Network {
    Network::new_regtest(
        zebra_chain::parameters::testnet::ConfiguredActivationHeights {
            canopy: Some(1),
            nu5: Some(1),
            ..Default::default()
        }
        .into(),
    )
}

/// Returns a state for `network` that has the Regtest genesis block, with its read-only service and
/// chain tip.
async fn state_with_regtest_genesis(
    network: &Network,
) -> Result<(StateService, zebra_state::ReadStateService, LatestChainTip), BoxError> {
    let (state, read, latest_chain_tip, _tip_changes) = zebra_state::init(
        StateConfig::ephemeral(),
        network,
        Height(0),
        ShieldedPoolFreezes::builtin(network),
        0,
    )
    .await;
    let state = Buffer::new(state, 10);
    state
        .clone()
        .oneshot(zebra_state::Request::CommitCheckpointVerifiedBlock(
            zebra_chain::block::genesis::regtest_genesis_block().into(),
        ))
        .await?;

    Ok((state, read, latest_chain_tip))
}

/// Returns a block that extends the best tip of the state that `read` reads, with a coinbase
/// transaction followed by `transactions`.
///
/// The block has the difficulty threshold, time and commitments that the state expects from a
/// child of the best tip, so it passes the state's part of the checks that authenticate a block for
/// early relay. Its proof of work isn't valid, which Regtest doesn't check.
async fn child_of_best_tip(
    read: &zebra_state::ReadStateService,
    transactions: Vec<Arc<zebra_chain::transaction::Transaction>>,
) -> Result<Arc<Block>, BoxError> {
    use zebra_chain::{
        block::{self, ChainHistoryBlockTxAuthCommitmentHash},
        parameters::NetworkUpgrade,
        transaction::{LockTime, Transaction},
        transparent,
    };
    use zebra_state::{ReadRequest, ReadResponse};

    let ReadResponse::ChainInfo(info) = read.clone().oneshot(ReadRequest::ChainInfo).await? else {
        panic!("chain-info request must return chain info");
    };
    let height = info.tip_height.next()?;
    let coinbase = Arc::new(Transaction::test_v5(
        NetworkUpgrade::Nu5,
        vec![transparent::Input::Coinbase {
            height,
            data: vec![0],
            sequence: u32::MAX,
        }],
        vec![transparent::Output::new(
            Amount::try_from(1).unwrap(),
            transparent::Script::new(&[0x51]),
        )],
        LockTime::unlocked(),
        height,
    ));

    // The other header fields are replaced below.
    let mut block =
        zebra_test::vectors::BLOCK_MAINNET_1687107_BYTES.zcash_deserialize_into::<Block>()?;
    block.transactions = std::iter::once(coinbase).chain(transactions).collect();
    let header = Arc::make_mut(&mut block.header);
    header.previous_block_hash = info.tip_hash;
    header.difficulty_threshold = info.expected_difficulty;
    header.time = info.cur_time.into();
    header.merkle_root = block.transactions.iter().map(|tx| tx.hash()).collect();
    Arc::make_mut(&mut block.header).commitment_bytes =
        <[u8; 32]>::from(ChainHistoryBlockTxAuthCommitmentHash::from_commitments(
            &info
                .chain_history_root
                .unwrap_or(block::CHAIN_HISTORY_ACTIVATION_RESERVED.into()),
            &block.auth_data_root(),
        ))
        .into();

    Ok(Arc::new(block))
}

/// A peer on a connection that negotiated compact block relay can send a block before it has
/// validated it. When the block passes the checks that authenticate it for early relay, and then
/// fails later validation, the draft Compact Block Relay ZIP says the node must not penalize the
/// peer, so the peer isn't scored. The block's hash commits to its authorizing data, so the
/// downloader ignores the hash after that.
///
/// The peer is still scored if it didn't negotiate compact block relay, if the verifier rejected
/// the block in its part of the early relay checks, or if the state can't authenticate the block.
#[tokio::test(flavor = "multi_thread")]
async fn authenticated_early_block_that_fails_later_does_not_score_serving_peer(
) -> Result<(), BoxError> {
    use zebra_chain::{
        block::{self, merkle},
        parameters::subsidy::SubsidyError,
        serialization::ZcashSerialize,
        transaction::Transaction,
    };
    use zebra_consensus::{BlockError, VerifyCheckpointError};

    let _init_guard = zebra_test::init();

    // A state with the Regtest genesis block, and a valid NU5 child of genesis, which passes the
    // state's part of the early relay checks.
    let network = regtest_with_nu5();
    let (state, read, latest_chain_tip) = state_with_regtest_genesis(&network).await?;
    let transaction = zebra_test::vectors::BLOCK_MAINNET_1687107_BYTES
        .zcash_deserialize_into::<Block>()?
        .transactions
        .into_iter()
        .find(|tx| tx.version() == 5 && tx.has_shielded_data())
        .unwrap();
    let block = child_of_best_tip(&read, vec![transaction.clone()]).await?;
    let hash = block.hash();

    // The same block with one byte of a signature flipped. It has the same hash and Merkle root,
    // but its authorizing data doesn't match the commitment in its header.
    let mut bytes = transaction.zcash_serialize_to_vec()?;
    let signature_byte = bytes.len() - 1 - usize::from(transaction.orchard_bundle().is_none());
    bytes[signature_byte] ^= 1;
    let mut forged = (*block).clone();
    forged.transactions[1] = bytes.zcash_deserialize_into::<Arc<Transaction>>()?;
    let forged = Arc::new(forged);
    assert_eq!(forged.hash(), hash);
    assert_eq!(forged.transactions[1].hash(), transaction.hash());
    assert_ne!(forged.auth_data_root(), block.auth_data_root());

    let later_failure: fn() -> RouterError =
        || VerifyBlockError::Transaction(TransactionError::BadBalance).into();
    let miner_fees: fn() -> RouterError = || {
        VerifyBlockError::Block {
            source: BlockError::Transaction(TransactionError::Subsidy(
                SubsidyError::InvalidMinerFees,
            )),
        }
        .into()
    };
    let funding_streams: fn() -> RouterError = || {
        VerifyBlockError::Block {
            source: BlockError::Transaction(TransactionError::Subsidy(
                SubsidyError::FundingStreamNotFound,
            )),
        }
        .into()
    };
    let merkle_root: fn() -> RouterError = || {
        VerifyBlockError::Block {
            source: BlockError::BadMerkleRoot {
                actual: merkle::Root([1; 32]),
                expected: merkle::Root([2; 32]),
            },
        }
        .into()
    };
    let checkpoint: fn() -> RouterError = || {
        VerifyCheckpointError::CoinbaseHeight {
            hash: block::Hash([0; 32]),
        }
        .into()
    };

    // A description, whether the block came from a negotiated connection, the block, the
    // verifier's error, and whether the peer is scored.
    let cases: [(&str, bool, &Arc<Block>, fn() -> RouterError, bool); 7] = [
        ("later failure", true, &block, later_failure, false),
        ("miner fees", true, &block, miner_fees, false),
        ("not negotiated", false, &block, later_failure, true),
        ("funding streams", true, &block, funding_streams, true),
        ("merkle root", true, &block, merkle_root, true),
        ("checkpoint", true, &block, checkpoint, true),
        ("forged body", true, &forged, later_failure, true),
    ];

    let peer = PeerSocketAddr::from(([192, 168, 180, 19], 10_000));
    for (case, early, served, error, scored) in cases {
        let expected_score = error().misbehavior_score();
        assert_ne!(expected_score, 0, "{case}: the error must score the peer");

        let (block_verifier, mut verifier_called) = failing_block_verifier(error);
        let (inbound, mut peer_set, _mempool, mut misbehavior) =
            setup_with_mock_mempool(block_verifier, state.clone(), latest_chain_tip.clone()).await;
        let mut inbound = inbound.with_compact_relay(network.clone(), read.clone());

        let response = inbound
            .ready()
            .await?
            .call(Request::AdvertiseBlock(hash, Some(peer)))
            .await?;
        assert_eq!(response, Response::Nil, "{case}");

        let blocks = vec![Available((served.clone(), Some(peer)))];
        peer_set
            .expect_request(Request::BlockDownload {
                hash,
                advertiser: Some(peer),
            })
            .await
            .respond(if early {
                Response::EarlyBlocks(blocks)
            } else {
                Response::Blocks(blocks)
            });

        let report = poll_for_misbehavior_report(&mut inbound, &mut misbehavior).await;
        assert!(
            verifier_called.try_recv().is_ok(),
            "{case}: the block must reach the verifier",
        );
        assert_eq!(
            report.map(|report| (report.addr, report.score)),
            scored.then_some((peer, expected_score)),
            "{case}",
        );

        if !scored {
            // The peer can advertise the block again, but it isn't downloaded or verified again.
            let response = inbound
                .ready()
                .await?
                .call(Request::AdvertiseBlock(hash, Some(peer)))
                .await?;
            assert_eq!(response, Response::Nil, "{case}");
            peer_set.expect_no_requests().await;
        }
    }

    Ok(())
}

/// A peer that negotiated compact block relay can relay a block once its parent is the peer's best
/// tip, so the block can fail later validation before its parent is committed here. Then the
/// downloader waits for the parent, and doesn't score the peer if the block passes the checks that
/// authenticate it for early relay once the parent is the best tip.
#[tokio::test(flavor = "multi_thread")]
async fn early_block_that_fails_before_its_parent_commits_does_not_score_serving_peer(
) -> Result<(), BoxError> {
    let _init_guard = zebra_test::init();

    let network = regtest_with_nu5();

    // The block's difficulty threshold, time and chain history commitment depend on its parent, so
    // the block is built on another state that already has the parent.
    let (scratch_state, scratch_read, _) = state_with_regtest_genesis(&network).await?;
    let parent = child_of_best_tip(&scratch_read, Vec::new()).await?;
    // Keep a handle until the test ends: dropping the last one shuts the state down, which can fail
    // the queued commit before the write task answers.
    scratch_state
        .clone()
        .oneshot(zebra_state::Request::CommitCheckpointVerifiedBlock(
            parent.clone().into(),
        ))
        .await?;
    let block = child_of_best_tip(&scratch_read, Vec::new()).await?;
    let hash = block.hash();

    let (state, read, latest_chain_tip) = state_with_regtest_genesis(&network).await?;
    let (block_verifier, mut verifier_called) = failing_block_verifier(|| {
        VerifyBlockError::Transaction(TransactionError::BadBalance).into()
    });
    let (inbound, mut peer_set, _mempool, mut misbehavior) =
        setup_with_mock_mempool(block_verifier, state.clone(), latest_chain_tip).await;
    let mut inbound = inbound.with_compact_relay(network, read);

    let peer = PeerSocketAddr::from(([192, 168, 180, 20], 10_000));
    let response = inbound
        .ready()
        .await?
        .call(Request::AdvertiseBlock(hash, Some(peer)))
        .await?;
    assert_eq!(response, Response::Nil);
    peer_set
        .expect_request(Request::BlockDownload {
            hash,
            advertiser: Some(peer),
        })
        .await
        .respond(Response::EarlyBlocks(vec![Available((
            block.clone(),
            Some(peer),
        ))]));

    timeout(Duration::from_secs(5), verifier_called.recv())
        .await?
        .expect("the block must reach the verifier");

    // The block failed before its parent was committed, so the downloader waits for the parent.
    let finished = timeout(
        Duration::from_secs(1),
        std::future::poll_fn(|cx| {
            futures::ready!(inbound.poll_ready(cx))
                .expect("the initialized inbound service must remain ready");
            let Setup::Initialized {
                block_downloads, ..
            } = &inbound.setup
            else {
                panic!("the inbound service must be initialized after serving the block");
            };

            if block_downloads.size_hint() == (0, Some(0)) {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        }),
    )
    .await;
    assert!(
        finished.is_err(),
        "the downloader must wait for the block's parent",
    );
    assert!(
        misbehavior.try_recv().is_err(),
        "the peer must not be scored while the downloader waits for the block's parent",
    );

    state
        .clone()
        .oneshot(zebra_state::Request::CommitCheckpointVerifiedBlock(
            parent.into(),
        ))
        .await?;

    let report = poll_for_misbehavior_report(&mut inbound, &mut misbehavior).await;
    assert_eq!(
        report.map(|report| (report.addr, report.score)),
        None,
        "a block that passes the checks once its parent is the best tip must not score the peer",
    );

    Ok(())
}

/// The block verifier only rejects a block for an invalid transaction after its part of the checks
/// that authenticate the block for early relay. So a peer that negotiated compact block relay isn't
/// scored for a block with an invalid transaction that passes those checks, and a peer that didn't
/// negotiate it is.
#[tokio::test(flavor = "multi_thread")]
async fn early_block_with_an_invalid_transaction_does_not_score_serving_peer(
) -> Result<(), BoxError> {
    use zebra_chain::{
        parameters::NetworkUpgrade,
        transaction::{LockTime, Transaction},
        transparent,
    };

    use crate::components::inbound::downloads::is_later_validation_failure;

    let _init_guard = zebra_test::init();

    let network = regtest_with_nu5();
    let (state, read, latest_chain_tip) = state_with_regtest_genesis(&network).await?;
    let (block_verifier, _transaction_verifier, _groth16_download_handle, _max_checkpoint_height) =
        zebra_consensus::router::init_test(ConsensusConfig::default(), &network, state.clone())
            .await;

    // A transaction without inputs is invalid, and the block verifier only checks that when it
    // verifies the block's transactions.
    let no_inputs = Arc::new(Transaction::test_v5(
        NetworkUpgrade::Nu5,
        Vec::new(),
        vec![transparent::Output::new(
            Amount::try_from(1).unwrap(),
            transparent::Script::new(&[0x51]),
        )],
        LockTime::unlocked(),
        Height(0),
    ));
    let block = child_of_best_tip(&read, vec![no_inputs]).await?;
    let hash = block.hash();

    let error = block_verifier
        .clone()
        .oneshot(zebra_consensus::Request::Commit(block.clone()))
        .await
        .expect_err("a block with a transaction without inputs is invalid");
    let Some(RouterError::Block { source }) = error.downcast_ref::<RouterError>() else {
        panic!("the block verifier must reject the block, got: {error:?}");
    };
    assert!(
        matches!(
            **source,
            VerifyBlockError::Transaction(TransactionError::NoInputs)
        ),
        "the block verifier must reject the transaction, got: {source:?}",
    );
    assert!(
        is_later_validation_failure(&*error),
        "an invalid transaction must be a later validation failure",
    );

    let peer = PeerSocketAddr::from(([192, 168, 180, 21], 10_000));
    for (early, scored) in [(true, false), (false, true)] {
        let (inbound, mut peer_set, _mempool, mut misbehavior) = setup_with_mock_mempool(
            block_verifier.clone(),
            state.clone(),
            latest_chain_tip.clone(),
        )
        .await;
        let mut inbound = inbound.with_compact_relay(network.clone(), read.clone());

        let response = inbound
            .ready()
            .await?
            .call(Request::AdvertiseBlock(hash, Some(peer)))
            .await?;
        assert_eq!(response, Response::Nil, "early: {early}");

        let blocks = vec![Available((block.clone(), Some(peer)))];
        peer_set
            .expect_request(Request::BlockDownload {
                hash,
                advertiser: Some(peer),
            })
            .await
            .respond(if early {
                Response::EarlyBlocks(blocks)
            } else {
                Response::Blocks(blocks)
            });

        let report = poll_for_misbehavior_report(&mut inbound, &mut misbehavior).await;
        assert_eq!(
            report.map(|report| (report.addr, report.score)),
            scored.then_some((peer, 100)),
            "early: {early}",
        );
    }

    Ok(())
}

/// A peer gets at most one unpenalized later failure per parent block. So a second block on the
/// same parent from the same peer, which passes the checks that authenticate it for early relay and
/// then fails later validation, scores the peer. So does the same block again, once the downloader
/// has forgotten it. A failure from another peer on the same parent, or from the same peer on a new
/// parent, doesn't.
#[tokio::test(flavor = "multi_thread")]
async fn second_early_block_failure_on_the_same_parent_scores_serving_peer() -> Result<(), BoxError>
{
    use zebra_chain::{
        parameters::NetworkUpgrade,
        transaction::{LockTime, Transaction},
        transparent,
    };

    let _init_guard = zebra_test::init();

    let network = regtest_with_nu5();
    let (state, read, latest_chain_tip) = state_with_regtest_genesis(&network).await?;
    let (block_verifier, _verifier_called) = failing_block_verifier(|| {
        VerifyBlockError::Transaction(TransactionError::BadBalance).into()
    });
    let (inbound, mut peer_set, _mempool, mut misbehavior) =
        setup_with_mock_mempool(block_verifier, state.clone(), latest_chain_tip).await;
    let mut inbound = inbound.with_compact_relay(network, read.clone());

    // Different transactions make different children of the best tip.
    let shielded = zebra_test::vectors::BLOCK_MAINNET_1687107_BYTES
        .zcash_deserialize_into::<Block>()?
        .transactions
        .into_iter()
        .find(|tx| tx.version() == 5 && tx.has_shielded_data())
        .unwrap();
    let no_inputs = Arc::new(Transaction::test_v5(
        NetworkUpgrade::Nu5,
        Vec::new(),
        vec![transparent::Output::new(
            Amount::try_from(1).unwrap(),
            transparent::Script::new(&[0x51]),
        )],
        LockTime::unlocked(),
        Height(0),
    ));
    let first = child_of_best_tip(&read, vec![shielded.clone()]).await?;
    let sibling = child_of_best_tip(&read, vec![no_inputs.clone()]).await?;
    let other_sibling = child_of_best_tip(&read, vec![shielded.clone(), no_inputs]).await?;

    let peer = PeerSocketAddr::from(([192, 168, 180, 22], 10_000));
    let other_peer = PeerSocketAddr::from(([192, 168, 180, 23], 10_000));

    assert_eq!(
        serve_failing_early_block(
            &mut inbound,
            &mut peer_set,
            &mut misbehavior,
            first.clone(),
            peer,
        )
        .await?,
        None,
        "the first failure must not score the peer",
    );

    // The downloader ignores the rejected block's hash.
    let response = inbound
        .ready()
        .await?
        .call(Request::AdvertiseBlock(first.hash(), Some(peer)))
        .await?;
    assert_eq!(response, Response::Nil);
    peer_set.expect_no_requests().await;
    assert!(
        misbehavior.try_recv().is_err(),
        "an ignored block must not score the peer",
    );

    // Once the downloader has forgotten the block, the same block again is another failure.
    let Setup::Initialized {
        block_downloads, ..
    } = &mut inbound.setup
    else {
        panic!("the inbound service must be initialized after serving a block");
    };
    block_downloads.forget_rejected_early_blocks();
    assert_eq!(
        serve_failing_early_block(&mut inbound, &mut peer_set, &mut misbehavior, first, peer)
            .await?,
        Some((peer, 100)),
        "the same block again on the same parent must score the peer",
    );

    assert_eq!(
        serve_failing_early_block(&mut inbound, &mut peer_set, &mut misbehavior, sibling, peer)
            .await?,
        Some((peer, 100)),
        "a second block on the same parent must score the peer",
    );
    assert_eq!(
        serve_failing_early_block(
            &mut inbound,
            &mut peer_set,
            &mut misbehavior,
            other_sibling,
            other_peer,
        )
        .await?,
        None,
        "another peer's failure on the same parent must not score that peer",
    );

    // Another block becomes the best tip, so the peer has an allowance for its children.
    let parent = child_of_best_tip(&read, Vec::new()).await?;
    state
        .clone()
        .oneshot(zebra_state::Request::CommitCheckpointVerifiedBlock(
            parent.into(),
        ))
        .await?;
    let child = child_of_best_tip(&read, vec![shielded]).await?;
    assert_eq!(
        serve_failing_early_block(&mut inbound, &mut peer_set, &mut misbehavior, child, peer)
            .await?,
        None,
        "a failure on a new parent must not score the peer",
    );

    Ok(())
}

/// Advertises `block` from `peer`, serves it to the download task on a connection that negotiated
/// compact block relay, and returns the address and score of the misbehaviour report for it, if
/// there is one.
///
/// The inbound service's block verifier must fail the block.
async fn serve_failing_early_block(
    inbound: &mut Inbound,
    peer_set: &mut MockService<Request, Response, PanicAssertion>,
    misbehavior: &mut tokio::sync::mpsc::Receiver<MisbehaviorReport>,
    block: Arc<Block>,
    peer: PeerSocketAddr,
) -> Result<Option<(PeerSocketAddr, u32)>, BoxError> {
    let hash = block.hash();
    let response = inbound
        .ready()
        .await?
        .call(Request::AdvertiseBlock(hash, Some(peer)))
        .await?;
    assert_eq!(response, Response::Nil);

    peer_set
        .expect_request(Request::BlockDownload {
            hash,
            advertiser: Some(peer),
        })
        .await
        .respond(Response::EarlyBlocks(vec![Available((block, Some(peer)))]));

    let report = poll_for_misbehavior_report(inbound, misbehavior).await;
    Ok(report.map(|report| (report.addr, report.score)))
}
