//! Fixed test vectors for the RPC retry queue.

use std::{fmt, sync::Arc, time::Duration};

use tokio::{sync::oneshot, task::JoinHandle};
use tower::buffer::Buffer;

use zebra_chain::{
    block::{self, Block, Height},
    chain_sync_status::MockSyncStatus,
    chain_tip::mock::{MockChainTip, MockChainTipSender},
    parameters::Network,
    serialization::{ZcashDeserializeInto, ZcashSerialize},
    transaction::{self, LockTime, Transaction, UnminedTx},
    transparent::{
        self, OutPoint, PqFormat, PqInput, PqLock, PqOutput, PqScheme, PQ_COMMITMENT_LEN,
    },
};
use zebra_consensus::{
    error::TransactionError,
    transaction::check::{
        MAX_STANDARD_PQ_SCRIPTSIG_SIZE, MAX_STANDARD_SCRIPTSIG_SIZE, MAX_STANDARD_TX_SIZE,
    },
};
use zebra_network::address_book_peers::MockAddressBookPeers;
use zebra_node_services::{
    mempool::{NonRetryableError, Request, Response},
    BoxError,
};
use zebra_state::{MinedTx, ReadRequest, ReadResponse};
use zebra_test::mock_service::{MockService, PanicAssertion};

use crate::{
    methods::{RpcImpl, RpcServer},
    queue::{Queue, Runner},
};

type TestMempool = MockService<Request, Response, PanicAssertion, BoxError>;
type TestReadState = MockService<ReadRequest, ReadResponse, PanicAssertion, BoxError>;
type TestRpc = RpcImpl<
    Buffer<TestMempool, Request>,
    Buffer<
        MockService<zebra_state::Request, zebra_state::Response, PanicAssertion, BoxError>,
        zebra_state::Request,
    >,
    Buffer<TestReadState, ReadRequest>,
    MockChainTip,
    MockAddressBookPeers,
    MockService<zebra_consensus::Request, block::Hash, PanicAssertion, BoxError>,
    MockSyncStatus,
>;

/// Builds a fresh `RpcImpl` connected to mock mempool, state, and chain-tip handles.
fn rpc_queue_harness() -> (
    TestRpc,
    JoinHandle<()>,
    TestMempool,
    TestReadState,
    MockChainTipSender,
) {
    let mempool: TestMempool = MockService::build().for_unit_tests();
    let state = MockService::build().for_unit_tests();
    let read_state: TestReadState = MockService::build().for_unit_tests();
    let block_verifier_router = MockService::build().for_unit_tests();

    let (chain_tip, chain_tip_sender) = MockChainTip::new();
    chain_tip_sender.send_best_tip_height(Height(1));

    let (_misbehavior_tx, misbehavior_rx) = tokio::sync::watch::channel(None);
    let (rpc, queue_task) = RpcImpl::new(
        Network::Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC queue test",
        Buffer::new(mempool.clone(), 5),
        Buffer::new(state, 1),
        Buffer::new(read_state.clone(), 5),
        block_verifier_router,
        MockSyncStatus::default(),
        chain_tip,
        MockAddressBookPeers::default(),
        misbehavior_rx,
        None,
    );

    (rpc, queue_task, mempool, read_state, chain_tip_sender)
}

/// Builds a V7 post-quantum transaction whose serialized size is controlled by `unlock_script`.
fn v7_pq_transaction(outpoint_byte: u8, unlock_script: Vec<u8>) -> Arc<Transaction> {
    Arc::new(Transaction::test_v7(
        vec![],
        vec![],
        vec![PqInput {
            outpoint: OutPoint {
                hash: transaction::Hash([outpoint_byte; 32]),
                index: 0,
            },
            sequence: u32::MAX,
            unlock_script: transparent::Script::new(&unlock_script),
        }],
        vec![PqOutput {
            value: 50_000.try_into().expect("valid amount"),
            lock: PqLock {
                format: PqFormat::ZERO,
                scheme: PqScheme::BONSAI,
                commitment: [0xaa; PQ_COMMITMENT_LEN],
            },
        }],
        LockTime::unlocked(),
        Height(1_000),
    ))
}

/// Builds a V4 legacy transparent transaction with the provided `script_sig`.
fn v4_legacy_transaction(outpoint_byte: u8, script_sig: Vec<u8>) -> Arc<Transaction> {
    Arc::new(Transaction::test_v4(
        vec![transparent::Input::PrevOut {
            outpoint: OutPoint {
                hash: transaction::Hash([outpoint_byte; 32]),
                index: 0,
            },
            unlock_script: transparent::Script::new(&script_sig),
            sequence: u32::MAX,
        }],
        vec![transparent::Output {
            value: 50_000.try_into().expect("valid amount"),
            lock_script: transparent::Script::new(&[0x51]),
        }],
        LockTime::unlocked(),
        Height(1_000),
    ))
}

/// Submits `tx` via `sendrawtransaction`, responds to `Request::Queue` with a verification error,
/// and asserts the expected JSON-RPC error code.
async fn submit_with_verification_error(
    rpc: &TestRpc,
    mempool: &mut TestMempool,
    tx: &Arc<Transaction>,
    err: BoxError,
    expected_code: i32,
) {
    let tx_hex = hex::encode(tx.zcash_serialize_to_vec().expect("transaction serializes"));
    let rpc_clone = rpc.clone();
    let send_task = tokio::spawn(async move { rpc_clone.send_raw_transaction(tx_hex, None).await });

    let (rsp_tx, rsp_rx) = oneshot::channel();
    let _ = rsp_tx.send(Err(err));
    mempool
        .expect_request(Request::Queue(vec![UnminedTx::from(tx.clone()).into()]))
        .await
        .respond(Response::Queued(vec![Ok(rsp_rx)]));

    let rpc_err = send_task
        .await
        .expect("task completes")
        .expect_err("mempool rejection returns RPC error");
    assert_eq!(rpc_err.code(), expected_code);
}

/// Advances the chain tip across `heights` and asserts that the background retry runner makes no
/// mempool or state requests.
async fn advance_blocks_expecting_no_retries(
    chain_tip_sender: &MockChainTipSender,
    mempool: &mut TestMempool,
    read_state: &mut TestReadState,
    heights: std::ops::RangeInclusive<u32>,
) {
    for height in heights {
        chain_tip_sender.send_best_tip_height(Height(height));
        tokio::time::advance(Duration::from_secs(160)).await;
        tokio::task::yield_now().await;
    }

    mempool.expect_no_requests().await;
    read_state.expect_no_requests().await;
}

/// Expects a single background retry cycle for `tx` on `next_height`, responding with `queue_reply`
/// when `Runner` re-submits `Request::Queue`.
async fn expect_single_retry_on_block(
    chain_tip_sender: &MockChainTipSender,
    mempool: &mut TestMempool,
    read_state: &mut TestReadState,
    tx: &Arc<Transaction>,
    next_height: u32,
    queue_reply: Result<oneshot::Receiver<Result<(), BoxError>>, BoxError>,
) {
    chain_tip_sender.send_best_tip_height(Height(next_height));
    tokio::time::advance(Duration::from_secs(160)).await;

    mempool
        .expect_request(Request::TransactionsByMinedId([tx.hash()].into()))
        .await
        .respond(Response::Transactions(vec![]));

    read_state
        .expect_request(ReadRequest::Transaction(tx.hash()))
        .await
        .respond(ReadResponse::Transaction(None));

    mempool
        .expect_request(Request::Queue(vec![UnminedTx::from(tx.clone()).into()]))
        .await
        .respond(Response::Queued(vec![queue_reply]));
    tokio::task::yield_now().await;
}

/// Permanently invalid or non-standard ~1.8 MB V7 PQ transactions submitted via
/// `sendrawtransaction` must not be retained and retried across upcoming blocks,
/// while transient missing-input failures within standard bounds still retry.
#[tokio::test(start_paused = true)]
async fn sendrawtransaction_does_not_retry_permanent_v7_pq_rejections() {
    let _init_guard = zebra_test::init();
    let (rpc, _queue_task, mut mempool, mut read_state, chain_tip_sender) = rpc_queue_harness();

    // 1. Consensus-invalid ~1.8 MB V7 PQ transaction.
    let invalid_pq_tx = v7_pq_transaction(1, vec![0x51; 1_800_000]);
    assert!(UnminedTx::from(invalid_pq_tx.clone()).size > 1_800_000);
    submit_with_verification_error(
        &rpc,
        &mut mempool,
        &invalid_pq_tx,
        Box::new(TransactionError::WrongConsensusBranchId),
        -25,
    )
    .await;

    // 2. Non-standard > 320 KB V7 PQ transaction (`NonStandardTransactionSize`).
    let nonstandard_pq_tx = v7_pq_transaction(2, vec![0x51; 1_800_000]);
    let nonstandard_size = UnminedTx::from(nonstandard_pq_tx.clone()).size;
    assert!(nonstandard_size > MAX_STANDARD_TX_SIZE);
    submit_with_verification_error(
        &rpc,
        &mut mempool,
        &nonstandard_pq_tx,
        Box::new(TransactionError::NonStandardTransactionSize {
            size: nonstandard_size,
        }),
        -25,
    )
    .await;

    // Advance across 5 new blocks: neither permanently rejected ~1.8 MB V7 PQ transaction
    // should be queried or re-submitted by the background retry runner.
    advance_blocks_expecting_no_retries(&chain_tip_sender, &mut mempool, &mut read_state, 2..=6)
        .await;

    // 3. A transient missing-PQ-coin failure (`TransparentInputNotFound`) within standard size
    // limits MUST still be retried when the next block is mined.
    let retryable_pq_tx = v7_pq_transaction(3, vec![0x51; 32]);
    submit_with_verification_error(
        &rpc,
        &mut mempool,
        &retryable_pq_tx,
        Box::new(TransactionError::TransparentInputNotFound),
        -25,
    )
    .await;

    // When the retry itself fails permanently (e.g. parent PQ coin was mined, then PQ signature
    // fails verification), the runner must evict it immediately rather than retrying on Height(8).
    let (rsp_tx, rsp_rx) = oneshot::channel();
    let _ = rsp_tx.send(Err(Box::new(NonRetryableError) as BoxError));
    expect_single_retry_on_block(
        &chain_tip_sender,
        &mut mempool,
        &mut read_state,
        &retryable_pq_tx,
        7,
        Ok(rsp_rx),
    )
    .await;

    advance_blocks_expecting_no_retries(&chain_tip_sender, &mut mempool, &mut read_state, 8..=8)
        .await;
    drop(rpc);
}

/// Missing-input or transient queue errors must NOT enqueue transactions with coin-independent
/// oversized legacy `scriptSig` (`> 1,650` bytes) or PQ `unlock_script` (`> 166,912` bytes),
/// whereas boundary-sized scripts within those limits still retry (`F-501`).
#[tokio::test(start_paused = true)]
async fn sendrawtransaction_does_not_queue_oversized_legacy_or_pq_unlock_scripts_on_missing_inputs()
{
    let _init_guard = zebra_test::init();
    let (rpc, _queue_task, mut mempool, mut read_state, chain_tip_sender) = rpc_queue_harness();

    // 1. Oversized legacy scriptSig (1,651 B > 1,650 B) failing with missing input.
    let oversized_legacy = v4_legacy_transaction(0x11, vec![0x51; MAX_STANDARD_SCRIPTSIG_SIZE + 1]);
    submit_with_verification_error(
        &rpc,
        &mut mempool,
        &oversized_legacy,
        Box::new(TransactionError::TransparentInputNotFound),
        -25,
    )
    .await;

    // 2. Oversized PQ unlock_script (166,913 B > 166,912 B, while total tx size < 320,000 B)
    // failing with missing input.
    let oversized_pq = v7_pq_transaction(0x22, vec![0x51; MAX_STANDARD_PQ_SCRIPTSIG_SIZE + 1]);
    assert!(
        UnminedTx::from(oversized_pq.clone()).size <= MAX_STANDARD_TX_SIZE,
        "fixture stays below the 320 KB whole-tx cap to isolate per-input PQ script bounds"
    );
    submit_with_verification_error(
        &rpc,
        &mut mempool,
        &oversized_pq,
        Box::new(TransactionError::TransparentInputNotFound),
        -25,
    )
    .await;

    advance_blocks_expecting_no_retries(&chain_tip_sender, &mut mempool, &mut read_state, 2..=6)
        .await;

    // 3. Exact-boundary 166,912-byte PQ unlock_script failing with missing input DOES retry.
    let boundary_pq = v7_pq_transaction(0x33, vec![0x51; MAX_STANDARD_PQ_SCRIPTSIG_SIZE]);
    submit_with_verification_error(
        &rpc,
        &mut mempool,
        &boundary_pq,
        Box::new(TransactionError::TransparentInputNotFound),
        -25,
    )
    .await;

    let (rsp_tx, rsp_rx) = oneshot::channel();
    let _ = rsp_tx.send(Ok(()));
    expect_single_retry_on_block(
        &chain_tip_sender,
        &mut mempool,
        &mut read_state,
        &boundary_pq,
        7,
        Ok(rsp_rx),
    )
    .await;

    advance_blocks_expecting_no_retries(&chain_tip_sender, &mut mempool, &mut read_state, 8..=8)
        .await;
    drop(rpc);
}

/// Same-`txid` / different-`wtxid` V7 transaction variants must preserve the first-seen queued
/// entry on `Queue::insert` (so an unverified witness-malleated twin cannot overwrite a pending
/// user submission, `F-500`) and evict when any witness variant with the same `txid` enters the
/// mempool or blockchain state.
#[tokio::test(start_paused = true)]
async fn queue_deduplicates_and_evicts_same_txid_different_wtxid_v7_variants() {
    let _init_guard = zebra_test::init();

    let tx_variant_a = v7_pq_transaction(9, vec![0x01, 0xaa]);
    let tx_variant_b = v7_pq_transaction(9, vec![0x01, 0xbb]);
    assert_eq!(
        tx_variant_a.hash(),
        tx_variant_b.hash(),
        "effecting data and txid must match"
    );
    assert_ne!(
        tx_variant_a.unmined_id(),
        tx_variant_b.unmined_id(),
        "different PQ unlock scripts must produce different wtxids"
    );

    let unmined_a = UnminedTx::from(tx_variant_a.clone());
    let unmined_b = UnminedTx::from(tx_variant_b.clone());

    // 1. `Queue::insert` must keep first-seen `unmined_a` when witness-malleated `unmined_b`
    // arrives with the same `txid`, preventing an attacker from overwriting `unmined_a`.
    let (mut runner, _sender) = Queue::start();
    runner.queue.insert(unmined_a.clone());
    runner.queue.insert(unmined_b.clone());
    assert_eq!(runner.queue.transactions().len(), 1);
    assert!(
        runner.queue.transactions().contains_key(&unmined_a.id),
        "first-seen queued transaction must not be overwritten by a witness-malleated twin"
    );

    // 2. `Runner::check_mempool` + `remove_committed` must evict `unmined_a` when
    // `unmined_b` (same `txid`, different `wtxid`) is already in the mempool.
    let mut mempool: TestMempool = MockService::build().for_unit_tests();
    let queued_ids = runner.transactions_as_hash_set();
    let check_mempool_task = tokio::spawn(Runner::check_mempool(mempool.clone(), queued_ids));

    mempool
        .expect_request(Request::TransactionsByMinedId([tx_variant_a.hash()].into()))
        .await
        .respond(Response::Transactions(vec![unmined_b.clone()]));

    let in_mempool = check_mempool_task.await.expect("check_mempool completes");
    runner.remove_committed(in_mempool);
    assert!(
        runner.queue.transactions().is_empty(),
        "queued variant must be evicted when a same-txid variant is in the mempool"
    );

    // 3. `Runner::check_state` + `remove_committed` must evict `unmined_a` when
    // `unmined_b` (same `txid`, different `wtxid`) is mined in `state`.
    runner.queue.insert(unmined_a.clone());
    assert_eq!(runner.queue.transactions().len(), 1);

    let mut read_state: TestReadState = MockService::build().for_unit_tests();
    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into()
        .expect("test block deserializes");

    let queued_ids = runner.transactions_as_hash_set();
    let check_state_task = tokio::spawn(Runner::check_state(read_state.clone(), queued_ids));

    read_state
        .expect_request(ReadRequest::Transaction(tx_variant_a.hash()))
        .await
        .respond(ReadResponse::Transaction(Some(MinedTx::new(
            tx_variant_b.clone(),
            Height(1),
            1,
            block.header.time,
            block.hash(),
        ))));

    let in_state = check_state_task.await.expect("check_state completes");
    runner.remove_committed(in_state);
    assert!(
        runner.queue.transactions().is_empty(),
        "queued variant must be evicted when a same-txid variant is mined in state"
    );

    // 4. End-to-end `sendrawtransaction`: submitting `tx_variant_a` then witness-malleated
    // `tx_variant_b` (both hitting `TransparentInputNotFound`) must retry `tx_variant_a`.
    let (rpc, _queue_task, mut rpc_mempool, mut rpc_read_state, chain_tip_sender) =
        rpc_queue_harness();
    submit_with_verification_error(
        &rpc,
        &mut rpc_mempool,
        &tx_variant_a,
        Box::new(TransactionError::TransparentInputNotFound),
        -25,
    )
    .await;
    submit_with_verification_error(
        &rpc,
        &mut rpc_mempool,
        &tx_variant_b,
        Box::new(TransactionError::TransparentInputNotFound),
        -25,
    )
    .await;

    let (rsp_tx, rsp_rx) = oneshot::channel();
    let _ = rsp_tx.send(Ok(()));
    expect_single_retry_on_block(
        &chain_tip_sender,
        &mut rpc_mempool,
        &mut rpc_read_state,
        &tx_variant_a,
        2,
        Ok(rsp_rx),
    )
    .await;
    drop(rpc);
}

/// In-flight duplicate `AlreadyQueued` rejections (`Error::source() == None`) must be enqueued by
/// `sendrawtransaction` and retained across `Runner` retries rather than treated as permanent
/// `NonRetryableError` failures (`F-502`).
#[tokio::test(start_paused = true)]
async fn sendrawtransaction_retries_in_flight_already_queued_collisions() {
    #[derive(Debug)]
    struct TransientAlreadyQueued;

    impl fmt::Display for TransientAlreadyQueued {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("transaction dropped because it is already queued for download")
        }
    }

    impl std::error::Error for TransientAlreadyQueued {}

    let _init_guard = zebra_test::init();
    let (rpc, _queue_task, mut mempool, mut read_state, chain_tip_sender) = rpc_queue_harness();

    let pq_tx = v7_pq_transaction(0x55, vec![0x51; 32]);
    let tx_hex = hex::encode(pq_tx.zcash_serialize_to_vec().expect("v7 serializes"));
    let rpc_clone = rpc.clone();
    let send_task = tokio::spawn(async move { rpc_clone.send_raw_transaction(tx_hex, None).await });

    // Initial submission collides with an in-flight ID-only peer download (`AlreadyQueued`).
    mempool
        .expect_request(Request::Queue(vec![UnminedTx::from(pq_tx.clone()).into()]))
        .await
        .respond(Response::Queued(vec![Err(Box::new(
            TransientAlreadyQueued,
        ))]));

    let rpc_err = send_task
        .await
        .expect("task completes")
        .expect_err("AlreadyQueued returns immediate RPC error while queueing retry");
    assert_eq!(rpc_err.code(), -1);

    // Block 2: in-flight peer download failed to admit the tx, and a second `AlreadyQueued`
    // collision during `Runner` retry must keep the tx queued rather than evicting it.
    expect_single_retry_on_block(
        &chain_tip_sender,
        &mut mempool,
        &mut read_state,
        &pq_tx,
        2,
        Err(Box::new(TransientAlreadyQueued)),
    )
    .await;

    // Block 3: retry succeeds and evicts the tx from `Queue`.
    let (rsp_tx, rsp_rx) = oneshot::channel();
    let _ = rsp_tx.send(Ok(()));
    expect_single_retry_on_block(
        &chain_tip_sender,
        &mut mempool,
        &mut read_state,
        &pq_tx,
        3,
        Ok(rsp_rx),
    )
    .await;

    advance_blocks_expecting_no_retries(&chain_tip_sender, &mut mempool, &mut read_state, 4..=5)
        .await;
    drop(rpc);
}

/// Tip-dependent lock-time (`LockedUntilAfterBlockHeight`, `LockedUntilAfterBlockTime`, such as
/// anti-fee-sniping wallets synced one block ahead) and immature shielded coinbase spends must be
/// enqueued for upcoming block retries, whereas permanently invalid unshielded coinbase spends are
/// not retried.
#[tokio::test(start_paused = true)]
async fn sendrawtransaction_retries_tip_dependent_lock_time_and_coinbase_maturity_errors() {
    use std::collections::HashMap;
    use zebra_consensus::transaction::check::tx_transparent_coinbase_spends_maturity;

    let _init_guard = zebra_test::init();
    let (rpc, _queue_task, mut mempool, mut read_state, chain_tip_sender) = rpc_queue_harness();

    // Build real immature (shielded-only outputs) vs permanently invalid unshielded coinbase spend
    // errors via `zebra-consensus`.
    let coinbase_outpoint = OutPoint {
        hash: transaction::Hash([0x61; 32]),
        index: 0,
    };
    let coinbase_utxo = transparent::Utxo::new(
        transparent::Output {
            value: 50_000.try_into().expect("valid amount"),
            lock_script: transparent::Script::new(&[0x51]),
        },
        Height(10),
        true,
    );
    let shielded_coinbase_spend = Transaction::test_v4(
        vec![transparent::Input::PrevOut {
            outpoint: coinbase_outpoint,
            unlock_script: transparent::Script::new(&[0x51]),
            sequence: u32::MAX,
        }],
        vec![],
        LockTime::unlocked(),
        Height(1_000),
    );
    let immature_err = tx_transparent_coinbase_spends_maturity(
        &Network::Mainnet,
        &shielded_coinbase_spend,
        Height(50),
        Arc::new(HashMap::new()),
        &HashMap::from([(coinbase_outpoint, coinbase_utxo.clone())]),
    )
    .expect_err("shielded coinbase spend before 100-block maturity fails");

    let unshielded_coinbase_spend = v4_legacy_transaction(0x61, vec![0x51]);
    let unshielded_err = tx_transparent_coinbase_spends_maturity(
        &Network::Mainnet,
        &unshielded_coinbase_spend,
        Height(200),
        Arc::new(HashMap::new()),
        &HashMap::from([(coinbase_outpoint, coinbase_utxo)]),
    )
    .expect_err("transparent-output coinbase spend fails permanently");

    // 1. Permanently invalid unshielded coinbase spend must NOT be queued for retries.
    submit_with_verification_error(
        &rpc,
        &mut mempool,
        &unshielded_coinbase_spend,
        Box::new(unshielded_err),
        -25,
    )
    .await;
    advance_blocks_expecting_no_retries(&chain_tip_sender, &mut mempool, &mut read_state, 2..=3)
        .await;

    // 2. Height-locked, time-locked, and immature-coinbase transactions MUST be queued and retried.
    let height_locked_tx = v7_pq_transaction(0x71, vec![0x51; 32]);
    let time_locked_tx = v7_pq_transaction(0x72, vec![0x51; 32]);
    let immature_tx = v7_pq_transaction(0x73, vec![0x51; 32]);

    for (tx, err) in [
        (
            &height_locked_tx,
            TransactionError::LockedUntilAfterBlockHeight(Height(4)),
        ),
        (
            &time_locked_tx,
            TransactionError::LockedUntilAfterBlockTime(chrono::Utc::now()),
        ),
        (&immature_tx, immature_err),
    ] {
        submit_with_verification_error(&rpc, &mut mempool, tx, Box::new(err), -25).await;
    }

    chain_tip_sender.send_best_tip_height(Height(4));
    tokio::time::advance(Duration::from_secs(160)).await;

    let expected_mined_ids = [
        height_locked_tx.hash(),
        time_locked_tx.hash(),
        immature_tx.hash(),
    ]
    .into();
    mempool
        .expect_request(Request::TransactionsByMinedId(expected_mined_ids))
        .await
        .respond(Response::Transactions(vec![]));

    let expected_state_hashes: std::collections::HashSet<_> = [
        height_locked_tx.hash(),
        time_locked_tx.hash(),
        immature_tx.hash(),
    ]
    .into();
    for _ in 0..3 {
        read_state
            .expect_request_that(|req| {
                matches!(req, ReadRequest::Transaction(h) if expected_state_hashes.contains(h))
            })
            .await
            .respond(ReadResponse::Transaction(None));
    }

    for tx in [&height_locked_tx, &time_locked_tx, &immature_tx] {
        let (rsp_tx, rsp_rx) = oneshot::channel();
        let _ = rsp_tx.send(Ok(()));
        mempool
            .expect_request(Request::Queue(vec![UnminedTx::from(tx.clone()).into()]))
            .await
            .respond(Response::Queued(vec![Ok(rsp_rx)]));
    }
    tokio::task::yield_now().await;

    advance_blocks_expecting_no_retries(&chain_tip_sender, &mut mempool, &mut read_state, 5..=5)
        .await;
    drop(rpc);
}

/// A 60-second stalled missing-input retry `rsp_rx` (`MEMPOOL_OUTPUT_LOOKUP_TIMEOUT`) must not
/// block `Runner::run` across the 25-second post-NU7/NU8 block spacing or starve other queued
/// transactions from being retried on schedule.
#[tokio::test(start_paused = true)]
async fn stalled_missing_input_retry_does_not_delay_next_spacing_tick_or_starve_other_queued_txs() {
    use zebra_chain::parameters::testnet::ConfiguredActivationHeights;

    let _init_guard = zebra_test::init();

    // NU8 active at height 10 => target block spacing is 25 seconds (< 60s AwaitOutput timeout).
    let network =
        zebra_chain::parameters::test_networks::with_activations(ConfiguredActivationHeights {
            nu8: Some(10),
            ..Default::default()
        });

    let mut mempool: TestMempool = MockService::build().for_unit_tests();
    let mut read_state: TestReadState = MockService::build().for_unit_tests();
    let (chain_tip, chain_tip_sender) = MockChainTip::new();
    chain_tip_sender.send_best_tip_height(Height(10));

    let (runner, queue_sender) = Queue::start();
    let runner_task =
        tokio::spawn(runner.run(mempool.clone(), read_state.clone(), chain_tip, network));
    // Let `Runner::run` enter its initial 25s sleep at `Height(10)`.
    tokio::task::yield_now().await;

    let stalled_tx = v7_pq_transaction(0x81, vec![0x51; 32]);
    let fast_tx = v7_pq_transaction(0x82, vec![0x51; 32]);
    let _ = queue_sender.send(UnminedTx::from(stalled_tx.clone()));
    let _ = queue_sender.send(UnminedTx::from(fast_tx.clone()));

    // Tick 1 (`t = 25s`, `Height(10)`): `stalled_tx` gets a `rsp_rx` that stays pending for 60s
    // (until `t = 85s`), while `fast_tx` fails retryably with `LockedUntilAfterBlockHeight`.
    chain_tip_sender.send_best_tip_height(Height(11));
    tokio::time::advance(Duration::from_secs(26)).await;

    mempool
        .expect_request(Request::TransactionsByMinedId(
            [stalled_tx.hash(), fast_tx.hash()].into(),
        ))
        .await
        .respond(Response::Transactions(vec![]));
    let pair_hashes: std::collections::HashSet<_> = [stalled_tx.hash(), fast_tx.hash()].into();
    for _ in 0..2 {
        read_state
            .expect_request_that(
                |req| matches!(req, ReadRequest::Transaction(h) if pair_hashes.contains(h)),
            )
            .await
            .respond(ReadResponse::Transaction(None));
    }

    let (stalled_rsp_tx, stalled_rsp_rx) = oneshot::channel();
    mempool
        .expect_request(Request::Queue(vec![
            UnminedTx::from(stalled_tx.clone()).into()
        ]))
        .await
        .respond(Response::Queued(vec![Ok(stalled_rsp_rx)]));

    let (fast_rsp_tx_1, fast_rsp_rx_1) = oneshot::channel();
    let _ = fast_rsp_tx_1.send(Err(
        Box::new(TransactionError::LockedUntilAfterBlockHeight(Height(12))) as BoxError,
    ));
    mempool
        .expect_request(Request::Queue(
            vec![UnminedTx::from(fast_tx.clone()).into()],
        ))
        .await
        .respond(Response::Queued(vec![Ok(fast_rsp_rx_1)]));
    tokio::task::yield_now().await;

    // Tick 2 (`t = 51s`, only +25s later — `stalled_rsp_rx` is STILL pending!):
    // `Runner` must wake on the 25s spacing schedule without blocking on `stalled_rsp_rx`, skip
    // duplicate `Request::Queue` for in-flight `stalled_tx`, and retry `fast_tx` immediately!
    chain_tip_sender.send_best_tip_height(Height(12));
    tokio::time::advance(Duration::from_secs(25)).await;

    mempool
        .expect_request(Request::TransactionsByMinedId(
            [stalled_tx.hash(), fast_tx.hash()].into(),
        ))
        .await
        .respond(Response::Transactions(vec![]));
    let pair_hashes: std::collections::HashSet<_> = [stalled_tx.hash(), fast_tx.hash()].into();
    for _ in 0..2 {
        read_state
            .expect_request_that(
                |req| matches!(req, ReadRequest::Transaction(h) if pair_hashes.contains(h)),
            )
            .await
            .respond(ReadResponse::Transaction(None));
    }

    let (fast_rsp_tx_2, fast_rsp_rx_2) = oneshot::channel();
    let _ = fast_rsp_tx_2.send(Ok(()));
    mempool
        .expect_request(Request::Queue(
            vec![UnminedTx::from(fast_tx.clone()).into()],
        ))
        .await
        .respond(Response::Queued(vec![Ok(fast_rsp_rx_2)]));
    tokio::task::yield_now().await;
    mempool.expect_no_requests().await;

    // Now simulate `stalled_tx`'s 60s `AwaitOutput` timeout resolving with retryable
    // `TransparentInputNotFound` before Tick 3 (`Height(12)`): `stalled_tx` is released from
    // `in_flight_ids` and retried cleanly on the next block, where it succeeds and is evicted.
    let _ = stalled_rsp_tx.send(Err(Box::new(TransactionError::TransparentInputNotFound)));
    tokio::task::yield_now().await;

    chain_tip_sender.send_best_tip_height(Height(13));
    tokio::time::advance(Duration::from_secs(25)).await;

    mempool
        .expect_request(Request::TransactionsByMinedId([stalled_tx.hash()].into()))
        .await
        .respond(Response::Transactions(vec![]));
    read_state
        .expect_request(ReadRequest::Transaction(stalled_tx.hash()))
        .await
        .respond(ReadResponse::Transaction(None));

    let (stalled_rsp_tx_2, stalled_rsp_rx_2) = oneshot::channel();
    let _ = stalled_rsp_tx_2.send(Ok(()));
    mempool
        .expect_request(Request::Queue(vec![
            UnminedTx::from(stalled_tx.clone()).into()
        ]))
        .await
        .respond(Response::Queued(vec![Ok(stalled_rsp_rx_2)]));
    tokio::task::yield_now().await;

    // Queue is now completely empty.
    tokio::time::advance(Duration::from_secs(25)).await;
    tokio::task::yield_now().await;
    mempool.expect_no_requests().await;
    read_state.expect_no_requests().await;

    drop(queue_sender);
    runner_task.abort();
}
