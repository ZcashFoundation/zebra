//! Fixed test vectors for the mempool.

#![allow(clippy::unwrap_in_result)]

use std::{collections::HashMap, sync::Arc, time::Duration};

use color_eyre::Report;
use tokio::{
    sync::Notify,
    time::{self, timeout},
};
use tower::{ServiceBuilder, ServiceExt};

use zebra_chain::{
    amount::Amount,
    block::Block,
    fmt::humantime_seconds,
    parameters::{
        testnet::{ConfiguredActivationHeights, ParametersBuilder},
        Network, NetworkUpgrade, ShieldedPoolFreezes,
    },
    serialization::{TrustedPreallocate, ZcashDeserializeInto},
    transaction::{Transaction, VerifiedUnminedTx},
    transparent::{self, OutPoint},
};
use zebra_consensus::transaction as tx;
use zebra_state::{Config as StateConfig, CHAIN_TIP_UPDATE_WAIT_LIMIT};
use zebra_test::mock_service::{MockService, PanicAssertion};

use crate::components::{
    mempool::{self, queue_checker::RATE_LIMIT_DELAY, *},
    sync::{RecentSyncLengths, SyncStatus},
};

/// A [`MockService`] representing the network service.
type MockPeerSet = MockService<zn::Request, zn::Response, PanicAssertion>;

/// The unmocked Zebra state service's type.
type StateService = Buffer<BoxService<zs::Request, zs::Response, zs::BoxError>, zs::Request>;

/// A [`MockService`] representing the Zebra transaction verifier service.
type MockTxVerifier =
    MockService<tx::MempoolRequest, tx::MempoolResponse, PanicAssertion, TransactionError>;

/// A stale NU6.2 branch ID has no peer score at NU6.3 activation.
#[test]
fn stale_branch_id_at_nu6_3_has_no_mempool_score() {
    let network = Network::Mainnet;
    let height = NetworkUpgrade::Nu6_3
        .activation_height(&network)
        .expect("NU6.3 has a mainnet activation height");

    assert_eq!(
        adjusted_mempool_misbehavior_score(
            &TransactionError::WrongConsensusBranchId,
            Some(NetworkUpgrade::Nu6_2),
            height,
            &network,
        ),
        0,
    );
}

/// An NU6.2 V5 Orchard deposit relayed at NU6.3 activation is rejected by the mempool verifier
/// with `WrongConsensusBranchId` rather than `NegativeOrchardValueBalance`, so a lagging pre-NU6.3
/// peer gets a zero mempool misbehaviour score during the activation grace period.
#[tokio::test]
async fn nu6_2_orchard_deposit_at_nu6_3_has_no_mempool_score() {
    use zebra_chain::transaction::arbitrary::with_orchard_value_balance;

    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let nu6_3_height = NetworkUpgrade::Nu6_3
        .activation_height(&network)
        .expect("NU6.3 has a mainnet activation height");

    let v5_orchard = Network::Mainnet
        .block_iter()
        .filter_map(|(_, bytes)| bytes.zcash_deserialize_into::<Block>().ok())
        .flat_map(|block| block.transactions)
        .find(|tx| !tx.is_coinbase() && tx.version() == 5 && tx.has_orchard_shielded_data())
        .expect("mainnet test vectors contain a V5 Orchard transaction");
    let mut deposit_tx = with_orchard_value_balance((*v5_orchard).clone(), -1);
    deposit_tx.set_network_upgrade(NetworkUpgrade::Nu6_2);

    let mut state: MockService<zs::Request, zs::Response, PanicAssertion> =
        MockService::build().for_unit_tests();
    let (_, mempool_rx) = tokio::sync::oneshot::channel::<
        MockService<
            zebra_node_services::mempool::Request,
            zebra_node_services::mempool::Response,
            PanicAssertion,
        >,
    >();
    let verifier = tx::MempoolTxVerifier::new(&network, state.clone(), mempool_rx);
    let error = verifier
        .oneshot(tx::MempoolRequest {
            transaction: Arc::new(deposit_tx.clone()).into(),
            height: nu6_3_height,
        })
        .await
        .expect_err("NU6.2 Orchard deposit must be rejected at NU6.3");
    state.expect_no_requests().await;

    assert_eq!(
        adjusted_mempool_misbehavior_score(
            &error,
            deposit_tx.network_upgrade(),
            nu6_3_height,
            &network,
        ),
        0,
    );
    assert_eq!(error, TransactionError::WrongConsensusBranchId);
}

/// An early NU6.3 branch ID has no peer score just before NU6.3 activation.
#[test]
fn early_branch_id_before_nu6_3_has_no_mempool_score() {
    let network = Network::Mainnet;
    let activation_height = NetworkUpgrade::Nu6_3
        .activation_height(&network)
        .expect("NU6.3 has a mainnet activation height");
    let height = activation_height
        .previous()
        .expect("NU6.3 activates above Height::MIN");

    assert_eq!(
        adjusted_mempool_misbehavior_score(
            &TransactionError::WrongConsensusBranchId,
            Some(NetworkUpgrade::Nu6_3),
            height,
            &network,
        ),
        0,
    );
}

/// An NU7 branch ID has no peer score on a Mainnet node that is still syncing below NU7, outside
/// the activation grace window.
#[test]
fn nu7_branch_id_has_no_mempool_score_while_syncing_below_nu7() {
    let network = Network::Mainnet;
    let activation_height = NetworkUpgrade::Nu7
        .activation_height(&network)
        .expect("NU7 has a mainnet activation height");
    // The first block above the 3,543,291 checkpoint, where a syncing node verified transactions.
    let height = (activation_height - 113).expect("NU7 activates far above Height::MIN");

    assert_eq!(
        adjusted_mempool_misbehavior_score(
            &TransactionError::WrongConsensusBranchId,
            Some(NetworkUpgrade::Nu7),
            height,
            &network,
        ),
        0,
    );
}

/// A branch ID for a later upgrade without an activation height has no peer score, because
/// another node can set a height for it before this release does. A branch ID for an earlier
/// upgrade keeps its score.
#[test]
fn unscheduled_later_branch_id_has_no_mempool_score() {
    let network = ParametersBuilder::default()
        .with_slow_start_interval(zebra_chain::block::Height::MIN)
        .with_activation_heights(ConfiguredActivationHeights {
            nu6_3: Some(10),
            nu7: None,
            ..Default::default()
        })
        .expect("activation heights are valid")
        .clear_funding_streams()
        .to_network()
        .expect("configured network is valid");
    assert_eq!(NetworkUpgrade::Nu7.activation_height(&network), None);

    let score = |upgrade| {
        adjusted_mempool_misbehavior_score(
            &TransactionError::WrongConsensusBranchId,
            Some(upgrade),
            Height(1_000),
            &network,
        )
    };
    assert_eq!(score(NetworkUpgrade::Nu7), 0);
    assert_eq!(score(NetworkUpgrade::Nu8), 0);
    assert_eq!(score(NetworkUpgrade::Nu6_2), 100);
}

/// A V7 transaction with a post-quantum (PQ) output, relayed one block before NU8, fails with
/// `WrongConsensusBranchId`, which scores 100, but the mempool gives its peer no score: the
/// transaction becomes valid at NU8. At NU8 a stale NU7 branch ID outside the grace period keeps
/// its score.
#[test]
fn v7_pq_transaction_one_block_before_nu8_has_no_mempool_score() {
    let nu8 = Height(1_000);
    let network =
        zebra_chain::parameters::test_networks::with_activations(ConfiguredActivationHeights {
            nu7: Some(1),
            nu8: Some(nu8.0),
            ..Default::default()
        });
    let pq_output = transparent::PqOutput::new(
        Amount::try_from(1_000).expect("valid amount"),
        transparent::PqLock {
            format: transparent::PqFormat::ZERO,
            scheme: transparent::PqScheme::BONSAI,
            commitment: [7; transparent::PQ_COMMITMENT_LEN],
        },
    );
    let transaction = Transaction::test_v7(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        vec![pq_output],
        zebra_chain::transaction::LockTime::unlocked(),
        Height(nu8.0 + 20),
    );
    let transaction_upgrade = transaction.network_upgrade();
    assert_eq!(transaction_upgrade, Some(NetworkUpgrade::Nu8));

    let error = TransactionError::WrongConsensusBranchId;
    assert_eq!(error.mempool_misbehavior_score(), 100);

    let before_nu8 = nu8.previous().expect("NU8 activates above Height::MIN");
    assert_eq!(
        adjusted_mempool_misbehavior_score(&error, transaction_upgrade, before_nu8, &network),
        0,
    );
    assert_eq!(
        adjusted_mempool_misbehavior_score(
            &error,
            Some(NetworkUpgrade::Nu7),
            Height(nu8.0 + 1_000),
            &network,
        ),
        100,
    );
}

/// A v4 Sapling deposit has no peer score from NU8, like any other v4 transaction from NU7, so a
/// peer that hasn't reached NU7 can relay one. A deposit with a branch ID keeps its score.
#[test]
fn v4_sapling_deposit_from_nu8_has_no_mempool_score() {
    // NU7 has no height of its own, so it activates with NU8, and a peer one block behind is at
    // NU6.3, which accepts v4 transactions.
    let network = ParametersBuilder::default()
        .with_slow_start_interval(zebra_chain::block::Height::MIN)
        .with_activation_heights(ConfiguredActivationHeights {
            nu6_3: Some(5),
            nu8: Some(10),
            ..Default::default()
        })
        .expect("activation heights are valid")
        .clear_funding_streams()
        .to_network()
        .expect("configured network is valid");
    let nu8 = NetworkUpgrade::Nu8
        .activation_height(&network)
        .expect("NU8 has an activation height");
    let before_nu8 = nu8.previous().expect("NU8 activates above Height::MIN");
    assert_eq!(
        NetworkUpgrade::current(&network, before_nu8),
        NetworkUpgrade::Nu6_3
    );

    let score = |error: &TransactionError, transaction_upgrade, height| {
        adjusted_mempool_misbehavior_score(error, transaction_upgrade, height, &network)
    };
    for height in [nu8, Height(10_000)] {
        // The version error doesn't score a v4 transaction, and the deposit rule, which runs
        // before it, doesn't either.
        let v4_unsupported = TransactionError::UnsupportedByNetworkUpgrade(4, NetworkUpgrade::Nu8);
        assert_eq!(score(&v4_unsupported, None, height), 0, "{height:?}");
        let deposit = TransactionError::NegativeSaplingValueBalance;
        assert_eq!(score(&deposit, None, height), 0, "{height:?}");
        assert_eq!(
            score(&deposit, Some(NetworkUpgrade::Nu8), height),
            100,
            "{height:?}"
        );
    }
}

/// An NU8 branch ID has no peer score where NU8 has no height, such as on Mainnet in this release,
/// so a peer that relays a transaction from a network where another node activated NU8 first
/// isn't banned. A v7 transaction always has the NU8 branch ID.
#[test]
fn nu8_branch_id_without_nu8_height_has_no_mempool_score() {
    let network = Network::Mainnet;
    assert_eq!(NetworkUpgrade::Nu8.activation_height(&network), None);
    let tip = NetworkUpgrade::Nu7
        .activation_height(&network)
        .expect("NU7 has a mainnet activation height");

    for height in [tip, Height(10_000_000)] {
        assert_eq!(
            adjusted_mempool_misbehavior_score(
                &TransactionError::WrongConsensusBranchId,
                Some(NetworkUpgrade::Nu8),
                height,
                &network,
            ),
            0,
            "{height:?}"
        );
    }
}

/// A stale NU6.2 branch ID at a maximum-height NU6.3 activation does not panic.
#[test]
fn stale_branch_id_at_max_nu6_3_height_has_no_mempool_score() {
    let network = ParametersBuilder::default()
        .with_slow_start_interval(zebra_chain::block::Height::MIN)
        .with_activation_heights(ConfiguredActivationHeights {
            before_overwinter: Some(1),
            overwinter: Some(2),
            sapling: Some(3),
            blossom: Some(4),
            heartwood: Some(5),
            canopy: Some(6),
            nu5: Some(7),
            nu6: Some(8),
            nu6_1: Some(9),
            nu6_2: Some(Height::MAX.0 - 1),
            nu6_3: Some(Height::MAX.0),
            nu7: None,
            nu8: None,
        })
        .expect("activation heights at Height::MAX are valid")
        .clear_funding_streams()
        .to_network()
        .expect("configured network is valid");

    assert_eq!(
        adjusted_mempool_misbehavior_score(
            &TransactionError::WrongConsensusBranchId,
            Some(NetworkUpgrade::Nu6_2),
            Height::MAX,
            &network,
        ),
        0,
    );
}

/// Lock-time rejections depend on our tip, so they have no peer score, unlike other errors.
#[test]
fn lock_time_rejections_have_no_mempool_score() {
    let network = Network::Mainnet;
    let height = Height(1_000_000);
    let score = |error| adjusted_mempool_misbehavior_score(&error, None, height, &network);

    assert_eq!(
        score(TransactionError::LockedUntilAfterBlockHeight(height)),
        0
    );
    assert_eq!(
        score(TransactionError::LockedUntilAfterBlockTime(
            chrono::Utc::now()
        )),
        0
    );
    assert_eq!(score(TransactionError::NoInputs), 100);
}

/// A V4 transaction signed for an adjacent upgrade fails its scripts, so script failures of
/// transactions without a branch ID field have no peer score near an activation, and keep it
/// elsewhere and for transactions that carry a branch ID.
#[test]
fn v4_script_failure_near_activation_has_no_mempool_score() {
    let network = Network::Mainnet;
    let activation_height = NetworkUpgrade::Nu6_3
        .activation_height(&network)
        .expect("NU6.3 has a mainnet activation height");
    let score = |transaction_upgrade, height| {
        adjusted_mempool_misbehavior_score(
            &TransactionError::Script(zebra_script::Error::ScriptInvalid),
            transaction_upgrade,
            height,
            &network,
        )
    };

    for (offset, expected) in [(-41, 100), (-40, 0), (-1, 0), (0, 0), (39, 0), (40, 100)] {
        let height =
            (activation_height + offset).expect("NU6.3 activates far from the height limits");
        assert_eq!(score(None, height), expected, "height offset {offset}");
        assert_eq!(score(Some(NetworkUpgrade::Nu6_3), height), 100);
    }
}

#[tokio::test]
async fn mempool_service_basic() -> Result<(), Report> {
    // Test multiple times to catch intermittent bugs since eviction is randomized
    for _ in 0..10 {
        mempool_service_basic_single().await?;
    }
    Ok(())
}

async fn mempool_service_basic_single() -> Result<(), Report> {
    // Using the mainnet for now
    let network = Network::Mainnet;

    // get the genesis block transactions from the Zcash blockchain.
    let mut unmined_transactions = network.unmined_transactions_in_blocks(1..=10);
    let genesis_transaction = unmined_transactions
        .next()
        .expect("Missing genesis transaction");
    let last_transaction = unmined_transactions.next_back().unwrap();
    let more_transactions = unmined_transactions.collect::<Vec<_>>();

    // Use as cost limit the costs of all transactions that will be
    // inserted except one (the genesis block transaction).
    let cost_limit = more_transactions.iter().map(|tx| tx.cost()).sum();

    let (
        mut service,
        _peer_set,
        _state_service,
        _chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, cost_limit, true).await;

    // Enable the mempool
    service.enable(&mut recent_syncs).await;

    // Insert the genesis block coinbase transaction into the mempool storage.
    let mut inserted_ids = HashSet::new();
    service
        .storage()
        .insert(genesis_transaction.clone(), Vec::new(), None)?;
    inserted_ids.insert(genesis_transaction.transaction.id);

    // Test `Request::TransactionIds`
    let response = service
        .ready()
        .await
        .unwrap()
        .call(Request::TransactionIds)
        .await
        .unwrap();
    let genesis_transaction_ids = match response {
        Response::TransactionIds(ids) => ids,
        _ => unreachable!("will never happen in this test"),
    };

    // Test `Request::TransactionsById`
    let genesis_transactions_hash_set = genesis_transaction_ids
        .iter()
        .copied()
        .collect::<HashSet<_>>();
    let response = service
        .ready()
        .await
        .unwrap()
        .call(Request::TransactionsById(
            genesis_transactions_hash_set.clone(),
        ))
        .await
        .unwrap();
    let transactions = match response {
        Response::Transactions(transactions) => transactions,
        _ => unreachable!("will never happen in this test"),
    };

    // Make sure the transaction from the blockchain test vector is the same as the
    // response of `Request::TransactionsById`
    assert_eq!(genesis_transaction.transaction, transactions[0]);

    // Test `Request::TransactionsByMinedId`
    // TODO: use a V5 tx to test if it's really matched by mined ID
    let genesis_transactions_mined_hash_set = genesis_transaction_ids
        .iter()
        .map(|txid| txid.mined_id())
        .collect::<HashSet<_>>();
    let response = service
        .ready()
        .await
        .unwrap()
        .call(Request::TransactionsByMinedId(
            genesis_transactions_mined_hash_set,
        ))
        .await
        .unwrap();
    let transactions = match response {
        Response::Transactions(transactions) => transactions,
        _ => unreachable!("will never happen in this test"),
    };

    // Make sure the transaction from the blockchain test vector is the same as the
    // response of `Request::TransactionsByMinedId`
    assert_eq!(genesis_transaction.transaction, transactions[0]);

    // Insert more transactions into the mempool storage.
    // This will cause the genesis transaction to be moved into rejected.
    // Skip the last (will be used later)
    for tx in more_transactions {
        inserted_ids.insert(tx.transaction.id);
        // Error must be ignored because a insert can trigger an eviction and
        // an error is returned if the transaction being inserted in chosen.
        let _ = service.storage().insert(tx.clone(), Vec::new(), None);
    }

    // Test `Request::RejectedTransactionIds`
    let response = service
        .ready()
        .await
        .unwrap()
        .call(Request::RejectedTransactionIds(
            genesis_transactions_hash_set,
        ))
        .await
        .unwrap();
    let rejected_ids = match response {
        Response::RejectedTransactionIds(ids) => ids,
        _ => unreachable!("will never happen in this test"),
    };

    assert!(rejected_ids.is_subset(&inserted_ids));

    // Test `Request::Queue`
    // Use the ID of the last transaction in the list
    let response = service
        .ready()
        .await
        .unwrap()
        .call(Request::Queue(vec![last_transaction.transaction.id.into()]))
        .await
        .unwrap();
    let queued_responses = match response {
        Response::Queued(queue_responses) => queue_responses,
        _ => unreachable!("will never happen in this test"),
    };
    assert_eq!(queued_responses.len(), 1);
    assert!(queued_responses[0].is_ok());
    assert_eq!(service.tx_downloads().in_flight(), 1);

    // Test `Request::QueueStats`
    let response = service
        .ready()
        .await
        .unwrap()
        .call(Request::QueueStats)
        .await
        .unwrap();

    let (actual_size, actual_bytes, actual_usage) = match response {
        Response::QueueStats {
            size,
            bytes,
            usage,
            fully_notified: None,
        } => (size, bytes, usage),
        _ => unreachable!("expected QueueStats response"),
    };

    // Expected values based on storage contents
    let expected_size = service.storage().transaction_count();
    let expected_bytes: usize = service
        .storage()
        .transactions()
        .values()
        .map(|tx| tx.transaction.size)
        .sum();

    // TODO: Derive memory usage when available
    let expected_usage = expected_bytes;

    assert_eq!(actual_size, expected_size, "QueueStats size mismatch");
    assert_eq!(actual_bytes, expected_bytes, "QueueStats bytes mismatch");
    assert_eq!(actual_usage, expected_usage, "QueueStats usage mismatch");

    Ok(())
}

/// An enabled Mainnet mempool, with the services from [`setup`] that it uses.
struct EnabledMempool {
    service: Mempool,
    /// Kept so that the services the mempool uses live as long as it does.
    _services: (
        MockPeerSet,
        StateService,
        ChainTipChange,
        MockTxVerifier,
        RecentSyncLengths,
        tokio::sync::broadcast::Receiver<MempoolChange>,
    ),
}

impl EnabledMempool {
    /// Returns an enabled Mainnet mempool, whose tip is the genesis block.
    async fn new() -> Self {
        let (
            mut service,
            peer_set,
            state_service,
            chain_tip_change,
            tx_verifier,
            mut recent_syncs,
            mempool_transaction_receiver,
        ) = setup(&Network::Mainnet, u64::MAX, true).await;
        service.enable(&mut recent_syncs).await;

        Self {
            service,
            _services: (
                peer_set,
                state_service,
                chain_tip_change,
                tx_verifier,
                recent_syncs,
                mempool_transaction_receiver,
            ),
        }
    }

    /// Stores the first transaction of Mainnet block 1, verified on the genesis tip, and returns
    /// its mined ID.
    fn insert_block_1_transaction(&mut self) -> zebra_chain::transaction::Hash {
        let transaction = Network::Mainnet
            .unmined_transactions_in_blocks(1..=1)
            .next()
            .unwrap();
        let hash = transaction.transaction.id.mined_id();
        self.service
            .storage()
            .insert(transaction, Vec::new(), Some(Height(0)))
            .unwrap();
        hash
    }

    /// Returns the best tip hash, which is the parent of the next block.
    fn tip_hash(&self) -> block::Hash {
        self.service.latest_chain_tip.best_tip_hash().unwrap()
    }

    /// Returns the mempool's answer to [`Request::VerifiedTransactionsForBlock`].
    async fn verified_transactions_for_block(
        &mut self,
        transaction_hashes: Vec<zebra_chain::transaction::Hash>,
        parent_hash: block::Hash,
    ) -> HashMap<zebra_chain::transaction::Hash, VerifiedUnminedTx> {
        let response = (&mut self.service)
            .oneshot(Request::VerifiedTransactionsForBlock {
                transaction_hashes: transaction_hashes.into(),
                parent_hash,
            })
            .await
            .unwrap();
        let Response::VerifiedTransactionsForBlock(candidates) = response else {
            panic!("expected verified block candidates");
        };
        candidates
    }
}

#[tokio::test]
async fn mempool_verified_transactions_for_block_returns_requested_subset() {
    timeout(Duration::from_secs(30), async {
        let mut mempool = EnabledMempool::new().await;

        let transactions: Vec<_> = Network::Mainnet
            .unmined_transactions_in_blocks(1..=4)
            .collect();
        for (index, transaction) in transactions[..3].iter().enumerate() {
            mempool
                .service
                .storage()
                .insert(
                    transaction.clone(),
                    Vec::new(),
                    (index == 0).then_some(Height(0)),
                )
                .unwrap();
        }

        let hashes: Vec<_> = transactions
            .iter()
            .map(|transaction| transaction.transaction.id.mined_id())
            .collect();
        // The answer has the entries that the test stored, unmodified apart from the time and
        // height that the mempool sets when it stores a transaction.
        let expected = [2, 0]
            .into_iter()
            .map(|index| {
                let hash = hashes[index];
                let stored = &mempool.service.storage().transactions()[&hash];
                let inserted = VerifiedUnminedTx {
                    time: stored.time,
                    height: stored.height,
                    ..transactions[index].clone()
                };
                (hash, inserted)
            })
            .collect();
        let parent_hash = mempool.tip_hash();
        let candidates = mempool
            .verified_transactions_for_block(vec![hashes[2], hashes[3], hashes[0]], parent_hash)
            .await;

        assert_eq!(candidates, expected);
        assert_eq!(candidates[&hashes[2]].height, None);
        assert_eq!(candidates[&hashes[0]].height, Some(Height(0)));
    })
    .await
    .expect("mempool candidate query must finish");
}

#[tokio::test]
async fn mempool_verified_transactions_for_block_requires_last_seen_tip() {
    timeout(Duration::from_secs(30), async {
        let mut mempool = EnabledMempool::new().await;
        let hash = mempool.insert_block_1_transaction();
        let parent_hash = mempool.tip_hash();
        let ActiveState::Enabled {
            last_seen_tip_hash, ..
        } = &mut mempool.service.active_state
        else {
            panic!("mempool was enabled");
        };
        *last_seen_tip_hash = block::Hash([0; 32]);
        assert_ne!(*last_seen_tip_hash, parent_hash);

        let candidates = mempool
            .verified_transactions_for_block(vec![hash], parent_hash)
            .await;
        assert!(candidates.is_empty());
    })
    .await
    .expect("mempool candidate query must finish");
}

#[tokio::test]
async fn mempool_verified_transactions_for_block_disabled_returns_empty() {
    timeout(Duration::from_secs(30), async {
        let network = Network::Mainnet;
        let (
            mut service,
            _peer_set,
            _state_service,
            _chain_tip_change,
            _tx_verifier,
            _recent_syncs,
            _mempool_transaction_receiver,
        ) = setup(&network, u64::MAX, true).await;
        assert!(!service.is_enabled());
        let transaction = network
            .unmined_transactions_in_blocks(1..=1)
            .next()
            .unwrap();
        let parent_hash = service.latest_chain_tip.best_tip_hash().unwrap();

        let response = (&mut service)
            .oneshot(Request::VerifiedTransactionsForBlock {
                transaction_hashes: vec![transaction.transaction.id.mined_id()].into(),
                parent_hash,
            })
            .await
            .unwrap();
        let Response::VerifiedTransactionsForBlock(candidates) = response else {
            panic!("expected verified block candidates");
        };
        assert!(candidates.is_empty());
        assert!(!service.is_enabled());
    })
    .await
    .expect("mempool candidate query must finish");
}

#[tokio::test]
async fn mempool_verified_transactions_for_block_rejects_oversized_batch() {
    timeout(Duration::from_secs(30), async {
        let mut mempool = EnabledMempool::new().await;
        let hash = mempool.insert_block_1_transaction();
        let parent_hash = mempool.tip_hash();
        let max_transactions = usize::try_from(Transaction::max_allocation()).unwrap();

        // The largest batch still gets an answer, with one entry, because its hashes are equal.
        let candidates = mempool
            .verified_transactions_for_block(vec![hash; max_transactions], parent_hash)
            .await;
        assert_eq!(candidates.len(), 1);

        let candidates = mempool
            .verified_transactions_for_block(vec![hash; max_transactions + 1], parent_hash)
            .await;
        assert!(candidates.is_empty());
    })
    .await
    .expect("mempool candidate query must finish");
}

#[tokio::test]
async fn mempool_queue() -> Result<(), Report> {
    // Test multiple times to catch intermittent bugs since eviction is randomized
    for _ in 0..10 {
        mempool_queue_single().await?;
    }
    Ok(())
}

async fn mempool_queue_single() -> Result<(), Report> {
    // Using the mainnet for now
    let network = Network::Mainnet;

    // Get transactions to use in the test
    let unmined_transactions = network.unmined_transactions_in_blocks(1..=10);
    let mut transactions = unmined_transactions.collect::<Vec<_>>();
    // Split unmined_transactions into:
    // [transactions..., new_tx]
    // A transaction not in the mempool that will be Queued
    let new_tx = transactions.pop().unwrap();

    // Use as cost limit the costs of all transactions that will be
    // inserted except the last.
    let cost_limit = transactions
        .iter()
        .take(transactions.len() - 1)
        .map(|tx| tx.cost())
        .sum();

    let (
        mut service,
        _peer_set,
        _state_service,
        _chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, cost_limit, true).await;

    // Enable the mempool
    service.enable(&mut recent_syncs).await;

    // Insert [transactions...] into the mempool storage.
    // This will cause the at least one transaction to be rejected, since
    // the cost limit is the sum of all costs except of the last transaction.
    for tx in transactions.iter() {
        // Error must be ignored because a insert can trigger an eviction and
        // an error is returned if the transaction being inserted in chosen.
        let _ = service.storage().insert(tx.clone(), Vec::new(), None);
    }

    // Test `Request::Queue` for a new transaction
    let response = service
        .ready()
        .await
        .unwrap()
        .call(Request::Queue(vec![new_tx.transaction.id.into()]))
        .await
        .unwrap();
    let queued_responses = match response {
        Response::Queued(queue_responses) => queue_responses,
        _ => unreachable!("will never happen in this test"),
    };
    assert_eq!(queued_responses.len(), 1);
    assert!(queued_responses[0].is_ok());

    // Test `Request::Queue` with all previously inserted transactions.
    // They should all be rejected; either because they are already in the mempool,
    // or because they are in the recently evicted list.
    let response = service
        .ready()
        .await
        .unwrap()
        .call(Request::Queue(
            transactions
                .iter()
                .map(|tx| tx.transaction.id.into())
                .collect(),
        ))
        .await
        .unwrap();
    let queued_responses = match response {
        Response::Queued(queue_responses) => queue_responses,
        _ => unreachable!("will never happen in this test"),
    };
    assert_eq!(queued_responses.len(), transactions.len());

    // Check if the responses are consistent
    let mut in_mempool_count = 0;
    let mut evicted_count = 0;
    for response in queued_responses {
        match response.unbox_mempool_error() {
            MempoolError::StorageEffectsChain(SameEffectsChainRejectionError::RandomlyEvicted) => {
                evicted_count += 1
            }
            MempoolError::InMempool => in_mempool_count += 1,
            error => panic!("transaction should not be rejected with reason {error:?}"),
        }
    }
    assert_eq!(in_mempool_count, transactions.len() - 1);
    assert_eq!(evicted_count, 1);

    Ok(())
}

#[tokio::test]
async fn mempool_service_stays_enabled_when_sync_status_falls_behind() -> Result<(), Report> {
    // Using the mainnet for now
    let network = Network::Mainnet;

    let (
        mut service,
        _peer_set,
        _state_service,
        _chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, u64::MAX, true).await;

    // get the genesis block transactions from the Zcash blockchain.
    let mut unmined_transactions = network.unmined_transactions_in_blocks(1..=10);
    let genesis_transaction = unmined_transactions
        .next()
        .expect("Missing genesis transaction");
    let more_transactions = unmined_transactions;

    // Test if mempool is disabled (it should start disabled)
    assert!(!service.is_enabled());

    // Enable the mempool
    service.enable(&mut recent_syncs).await;

    assert!(service.is_enabled());

    // Insert the genesis block coinbase transaction into the mempool storage.
    service
        .storage()
        .insert(genesis_transaction.clone(), Vec::new(), None)?;

    // Test if the mempool answers correctly (i.e. is enabled)
    let response = service
        .ready()
        .await
        .unwrap()
        .call(Request::TransactionIds)
        .await
        .unwrap();
    let _genesis_transaction_ids = match response {
        Response::TransactionIds(ids) => ids,
        _ => unreachable!("will never happen in this test"),
    };

    // Queue a transaction for download
    // Use the ID of the last transaction in the list
    let txid = more_transactions.last().unwrap().transaction.id;
    let response = service
        .ready()
        .await
        .unwrap()
        .call(Request::Queue(vec![txid.into()]))
        .await
        .unwrap();
    let queued_responses = match response {
        Response::Queued(queue_responses) => queue_responses,
        _ => unreachable!("will never happen in this test"),
    };
    assert_eq!(queued_responses.len(), 1);
    assert!(queued_responses[0].is_ok());
    assert_eq!(service.tx_downloads().in_flight(), 1);

    // Pretend sync status is far from tip. Once active, the mempool
    // should not shut down based on that heuristic alone.
    service.sync_far_from_tip(&mut recent_syncs).await;

    // Test if mempool stays enabled.
    assert!(service.is_enabled());
    assert_eq!(service.tx_downloads().in_flight(), 1);

    // Test if the mempool keeps returning its transactions when sync status
    // falls behind.
    let response = service
        .ready()
        .await
        .unwrap()
        .call(Request::TransactionIds)
        .await
        .unwrap();
    match response {
        Response::TransactionIds(ids) => {
            assert_eq!(
                ids.len(),
                1,
                "mempool should keep transactions when sync status falls behind"
            )
        }
        _ => unreachable!("will never happen in this test"),
    };

    // Test if mempool returns QueueStats correctly when sync status
    // falls behind.
    let response = service
        .ready()
        .await
        .unwrap()
        .call(Request::QueueStats)
        .await
        .unwrap();

    let (size, bytes, usage, fully_notified) = match response {
        Response::QueueStats {
            size,
            bytes,
            usage,
            fully_notified,
        } => (size, bytes, usage, fully_notified),
        _ => unreachable!("expected QueueStats response"),
    };

    assert_eq!(
        size, 1,
        "size should not be cleared when sync status falls behind"
    );
    assert!(bytes > 0, "bytes should not be cleared");
    assert!(usage > 0, "usage should not be cleared");
    assert_eq!(
        fully_notified, None,
        "fully_notified is currently always None: a placeholder pending the regtest \
         network-info TODO in the QueueStats handler"
    );

    Ok(())
}

/// Check that a disabled mempool does not consume the latest tip action until
/// sync status says Zebra is close enough to activate it.
///
/// Regression test: `poll_ready()` used to call `last_tip_change()` before
/// checking the initial-activation gate. If Zebra was still far from tip, that
/// consumed the only available tip action and left the disabled mempool unable
/// to activate when sync status later caught up without another tip change.
#[tokio::test]
async fn disabled_mempool_keeps_tip_action_until_sync_status_catches_up() -> Result<(), Report> {
    let network = Network::Mainnet;

    let (
        mut service,
        _peer_set,
        _state_service,
        _chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, u64::MAX, true).await;

    assert!(!service.is_enabled());

    // Poll while sync status says Zebra is far from tip. The mempool
    // must remain disabled, but it must not consume the latest chain-tip action.
    SyncStatus::sync_far_from_tip(&mut recent_syncs);
    service.dummy_call().await;
    assert!(!service.is_enabled());

    // Now catch up without committing another block. The same tip action should
    // still be available for initial activation.
    SyncStatus::sync_close_to_tip(&mut recent_syncs);
    service.dummy_call().await;
    assert!(service.is_enabled());

    Ok(())
}

/// Check that short sync batches don't start the mempool on Mainnet while the best tip is old.
///
/// A node with few useful peers also gets short sync batches, so sync status alone can report
/// that Zebra is close to the tip while it is still syncing.
#[tokio::test]
async fn mempool_stays_disabled_with_short_sync_batches_and_old_tip() -> Result<(), Report> {
    let network = Network::Mainnet;

    let (
        mut service,
        _peer_set,
        _state_service,
        _chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, u64::MAX, true).await;

    // The best tip is the 2016 genesis block.
    service.skip_tip_age_check = false;

    service.enable(&mut recent_syncs).await;
    assert!(
        service.sync_status.is_close_to_tip(),
        "short sync batches report that Zebra is close to the tip"
    );
    assert!(!service.is_enabled());

    // Without the tip age check, the same sync status starts the mempool from the same tip
    // action, so the check above is what kept it disabled.
    service.skip_tip_age_check();
    service.dummy_call().await;
    assert!(service.is_enabled());

    Ok(())
}

/// Check the best tip age limit for starting the mempool, which only applies on Mainnet.
#[test]
fn near_network_tip_requires_recent_mainnet_tip() {
    let now = chrono::Utc::now();
    let (chain_tip, chain_tip_sender) = zebra_chain::chain_tip::mock::MockChainTip::new();

    assert!(
        !mempool::is_near_network_tip(&Network::Mainnet, &chain_tip, now),
        "an empty Mainnet state is not near the network tip"
    );

    for (tip_age, is_near) in [
        (-chrono::Duration::minutes(5), true),
        (chrono::Duration::zero(), true),
        (MAX_START_TIP_AGE, true),
        (MAX_START_TIP_AGE + chrono::Duration::seconds(1), false),
        (chrono::Duration::days(30), false),
    ] {
        chain_tip_sender.send_best_tip_block_time(now - tip_age);
        assert_eq!(
            mempool::is_near_network_tip(&Network::Mainnet, &chain_tip, now),
            is_near,
            "Mainnet tip age: {tip_age}"
        );
    }

    // Test networks start on sync status alone, so miners can restart a stalled network.
    for network in [
        Network::new_default_testnet(),
        Network::new_regtest(Default::default()),
    ] {
        assert!(
            mempool::is_near_network_tip(&network, &chain_tip, now),
            "{network} with an old tip"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mempool_cancel_mined() -> Result<(), Report> {
    let block1: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into()
        .unwrap();
    let block2: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_2_BYTES
        .zcash_deserialize_into()
        .unwrap();

    // Using the mainnet for now
    let network = Network::Mainnet;

    let (
        mut mempool,
        _peer_set,
        mut state_service,
        mut chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        mut mempool_transaction_receiver,
    ) = setup(&network, u64::MAX, true).await;

    // Enable the mempool
    mempool.enable(&mut recent_syncs).await;
    assert!(mempool.is_enabled());

    // Query the mempool to make it poll chain_tip_change
    mempool.dummy_call().await;

    // Push block 1 to the state
    state_service
        .ready()
        .await
        .unwrap()
        .call(zebra_state::Request::CommitCheckpointVerifiedBlock(
            block1.clone().into(),
        ))
        .await
        .unwrap();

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

    // Query the mempool to make it poll chain_tip_change
    mempool.dummy_call().await;

    // Queue transaction from block 2 for download.
    // It can't be queued before because block 1 triggers a network upgrade,
    // which cancels all downloads.
    let txid = block2.transactions[0].unmined_id();
    let response = mempool
        .ready()
        .await
        .unwrap()
        .call(Request::Queue(vec![txid.into()]))
        .await
        .unwrap();
    let mut queued_responses = match response {
        Response::Queued(queue_responses) => queue_responses,
        _ => unreachable!("will never happen in this test"),
    };
    assert_eq!(queued_responses.len(), 1);

    let queued_response = queued_responses
        .pop()
        .expect("already checked that there is exactly 1 item in Vec")
        .expect("initial queue checks result should be Ok");

    assert_eq!(mempool.tx_downloads().in_flight(), 1);

    // Push block 2 to the state
    state_service
        .oneshot(zebra_state::Request::CommitCheckpointVerifiedBlock(
            block2.clone().into(),
        ))
        .await
        .unwrap();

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

    // This is done twice because after the first query the cancellation
    // is picked up by select!, and after the second the mempool gets the
    // result and the download future is removed.
    for _ in 0..2 {
        // Query the mempool just to poll it and make it cancel the download.
        mempool.dummy_call().await;
        // Sleep to avoid starvation and make sure the cancellation is picked up.
        time::sleep(time::Duration::from_millis(100)).await;
    }

    // Check if download was cancelled.
    assert_eq!(mempool.tx_downloads().in_flight(), 0);

    assert!(
        queued_response
            .await
            .expect("channel should not be closed")
            .is_err(),
        "queued tx should fail to download and verify due to chain tip change"
    );

    let mempool_change = timeout(Duration::from_secs(3), mempool_transaction_receiver.recv())
        .await
        .expect("should not timeout")
        .expect("recv should return Ok");

    assert_eq!(
        mempool_change,
        MempoolChange::invalidated([txid].into_iter().collect())
    );

    Ok(())
}

/// The mempool clears its transactions when the next block is the first NU8 block. It verifies
/// transactions against the next block, and NU8 activates post-quantum (PQ) transparent inputs
/// and outputs, so the first NU8 block only gets transactions checked under NU8's rules.
#[tokio::test(flavor = "multi_thread")]
async fn the_mempool_clears_when_the_next_block_activates_nu8() -> Result<(), Report> {
    let _init_guard = zebra_test::init();

    let nu8 = 10;
    let network =
        zebra_chain::parameters::test_networks::with_activations(ConfiguredActivationHeights {
            nu8: Some(nu8),
            ..Default::default()
        });

    // The mempool follows a chain tip that this test sets. The state answers the mempool's
    // retries of the cleared transactions.
    let (mut tips, latest_chain_tip, chain_tip_change) =
        zebra_state::ChainTipSender::new(None, &network);
    let (state, _, _, _) = zebra_state::init(
        StateConfig::ephemeral(),
        &network,
        Height::MAX,
        ShieldedPoolFreezes::builtin(&network),
        0,
    )
    .await;
    let peer_set: MockPeerSet = MockService::build().for_unit_tests();
    let tx_verifier: MockTxVerifier = MockService::build().for_unit_tests();
    let (sync_status, mut recent_syncs) = SyncStatus::new();
    let (misbehavior_tx, _misbehavior_rx) = tokio::sync::mpsc::channel(1);
    let (mut mempool, mempool_transaction_subscriber, _transaction_verified) = Mempool::new(
        &network,
        &mempool::Config::default(),
        Buffer::new(BoxService::new(peer_set), 1),
        ServiceBuilder::new().buffer(10).service(state),
        Buffer::new(BoxService::new(tx_verifier), 1),
        sync_status,
        latest_chain_tip,
        chain_tip_change,
        misbehavior_tx,
    );
    let mut mempool_changes = mempool_transaction_subscriber.subscribe();
    tokio::spawn(async move { while mempool_changes.recv().await.is_ok() {} });

    let mut set_tip = |height: u32| {
        tips.set_best_non_finalized_tip(zebra_state::ChainTipBlock {
            hash: block::Hash([height as u8; 32]),
            height: Height(height),
            time: chrono::Utc::now(),
            transactions: Vec::new(),
            transaction_hashes: Arc::from([]),
            previous_block_hash: block::Hash([height as u8 - 1; 32]),
        })
    };

    set_tip(nu8 - 3);
    mempool.enable(&mut recent_syncs).await;
    assert!(mempool.is_enabled());

    // A Bonsai lock: format 0, scheme 1, then the commitment.
    let mut lookup_key = [1; transparent::PQ_LOOKUP_KEY_BYTES];
    lookup_key[..2].copy_from_slice(&[0, 1]);
    let bonsai_lock =
        transparent::PqLock::from_lookup_key(&lookup_key).expect("format 0 and Bonsai are defined");
    let pq_spend = VerifiedUnminedTx::new(
        Arc::new(Transaction::test_v7(
            Vec::new(),
            Vec::new(),
            vec![transparent::PqInput {
                outpoint: OutPoint {
                    hash: zebra_chain::transaction::Hash([1; 32]),
                    index: 0,
                },
                sequence: u32::MAX,
                unlock_script: transparent::Script::new(&[0; 8_000]),
            }],
            vec![transparent::PqOutput::new(
                Amount::try_from(10_000)?,
                bonsai_lock,
            )],
            zebra_chain::transaction::LockTime::unlocked(),
            Height(1_000),
        ))
        .into(),
        Amount::try_from(1_000_000)?,
        0,
        1,
        Arc::new(Vec::new()),
    )?;
    let id = pq_spend.transaction.id;
    mempool.storage().insert(pq_spend, Vec::new(), None)?;

    // The next block is below NU8, so the mempool keeps its transactions.
    set_tip(nu8 - 2);
    mempool.dummy_call().await;
    assert!(mempool.storage().contains_transaction_exact(&id.mined_id()));

    // The next block is the first NU8 block, so the mempool clears its transactions.
    set_tip(nu8 - 1);
    mempool.dummy_call().await;
    assert_eq!(mempool.storage().transaction_count(), 0);

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn mempool_cancel_downloads_after_network_upgrade() -> Result<(), Report> {
    // Use a configured Testnet where a network upgrade activates at height 2.
    //
    // The mempool resets (and cancels pending downloads) when the chain tip reaches the block
    // *before* a network upgrade activation height, because that next height is what the next
    // block is verified against (see `ChainTipChange::action`). So committing the block at
    // height 1, whose next height (2) is the Overwinter activation height, triggers a
    // network-upgrade reset that must cancel all pending transaction downloads.
    //
    // We can't use Mainnet here: the only activation height reachable with the available block
    // vectors is `BeforeOverwinter` (height 1), whose reset fires at the genesis block (height
    // 0). That reset is consumed while enabling the mempool, so it can't cancel a later download.
    let network = ParametersBuilder::default()
        .with_slow_start_interval(zebra_chain::block::Height::MIN)
        .with_activation_heights(ConfiguredActivationHeights {
            before_overwinter: Some(1),
            overwinter: Some(2),
            sapling: Some(3),
            blossom: Some(4),
            heartwood: Some(5),
            canopy: Some(6),
            nu5: Some(7),
            nu6: Some(8),
            nu6_1: Some(9),
            nu6_2: Some(10),
            nu6_3: Some(11),
            nu7: Some(12),
            nu8: None,
        })
        .expect("activation heights are valid")
        .extend_funding_streams()
        .expect("halving height and funding stream address interval are valid")
        .to_network()
        .expect("configured network is valid");

    let genesis_block: Arc<Block> = zebra_test::vectors::BLOCK_TESTNET_GENESIS_BYTES
        .zcash_deserialize_into()
        .unwrap();
    let block1: Arc<Block> = zebra_test::vectors::BLOCK_TESTNET_1_BYTES
        .zcash_deserialize_into()
        .unwrap();
    let block2: Arc<Block> = zebra_test::vectors::BLOCK_TESTNET_2_BYTES
        .zcash_deserialize_into()
        .unwrap();

    // Don't commit the genesis block during setup: we commit it below so we control when the
    // mempool first sees a chain tip (it can only be enabled once there is a tip).
    let (
        mut mempool,
        mut peer_set,
        mut state_service,
        mut chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, u64::MAX, false).await;

    // Commit the genesis block so the mempool can be enabled (it requires a chain tip).
    state_service
        .ready()
        .await
        .unwrap()
        .call(zebra_state::Request::CommitCheckpointVerifiedBlock(
            genesis_block.clone().into(),
        ))
        .await
        .unwrap();
    chain_tip_change
        .wait_for_tip_change()
        .await
        .expect("unexpected chain tip update failure");

    // Enable the mempool
    mempool.enable(&mut recent_syncs).await;
    assert!(mempool.is_enabled());

    // Queue transaction from block 2 for download. Block 2 is never committed, so the
    // transaction is never mined and the download can be retried after the reset.
    let txid = block2.transactions[0].unmined_id();
    let response = mempool
        .ready()
        .await
        .unwrap()
        .call(Request::Queue(vec![txid.into()]))
        .await
        .unwrap();
    let queued_responses = match response {
        Response::Queued(queue_responses) => queue_responses,
        _ => unreachable!("will never happen in this test"),
    };
    assert_eq!(queued_responses.len(), 1);
    assert!(queued_responses[0].is_ok());
    assert_eq!(mempool.tx_downloads().in_flight(), 1);

    // Query the mempool to make it poll chain_tip_change
    mempool.dummy_call().await;

    // Push block 1 to the state. Its next height (2) is the Overwinter activation height, so this
    // triggers a network-upgrade reset, which must cancel all pending transaction downloads.
    state_service
        .ready()
        .await
        .unwrap()
        .call(zebra_state::Request::CommitCheckpointVerifiedBlock(
            block1.clone().into(),
        ))
        .await
        .unwrap();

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

    // Ignore all the previous network requests.
    while let Some(_request) = peer_set.try_next_request().await {}

    // Query the mempool to make it poll chain_tip_change
    mempool.dummy_call().await;

    // Check if download was cancelled and transaction was retried.
    let request = peer_set
        .try_next_request()
        .await
        .expect("unexpected missing mempool retry");

    assert_eq!(
        request.request(),
        &zebra_network::Request::TransactionsById(iter::once(txid).collect()),
    );
    assert_eq!(mempool.tx_downloads().in_flight(), 1);

    Ok(())
}

/// The mempool resets, and cancels its pending downloads, when the chain tip reaches the block
/// before a shielded pool freeze height, like it does before a network upgrade activation. The
/// state applies the freeze heights that `zebra_state::init` gets.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_cancel_downloads_before_a_shielded_pool_freeze_height() -> Result<(), Report> {
    use zebra_chain::shielded_pool::ShieldedPool;

    // No network upgrade activates at Mainnet height 2, so only the freeze resets the mempool when
    // block 1 is committed.
    let network = Network::Mainnet;
    let freezes =
        ShieldedPoolFreezes::default().with_configured_height(ShieldedPool::Sapling, Height(2));

    let block1: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into()
        .unwrap();
    let block2: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_2_BYTES
        .zcash_deserialize_into()
        .unwrap();

    let (
        mut mempool,
        mut peer_set,
        mut state_service,
        mut chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup_with_shielded_pool_freezes(
        &network,
        mempool::Config {
            tx_cost_limit: u64::MAX,
            ..Default::default()
        },
        true,
        true,
        freezes,
    )
    .await;

    mempool.enable(&mut recent_syncs).await;
    assert!(mempool.is_enabled());

    // Queue a transaction from block 2 for download. Block 2 is never committed, so the
    // transaction is never mined and the download can be retried after the reset.
    let txid = block2.transactions[0].unmined_id();
    let response = mempool
        .ready()
        .await
        .unwrap()
        .call(Request::Queue(vec![txid.into()]))
        .await
        .unwrap();
    let Response::Queued(queued_responses) = response else {
        unreachable!("the mempool responds to a queue request with queue responses")
    };
    assert_eq!(queued_responses.len(), 1);
    assert!(queued_responses[0].is_ok());
    assert_eq!(mempool.tx_downloads().in_flight(), 1);

    // Query the mempool to make it poll chain_tip_change
    mempool.dummy_call().await;

    // Push block 1 to the state. Its next height (2) is the freeze height.
    state_service
        .ready()
        .await
        .unwrap()
        .call(zebra_state::Request::CommitCheckpointVerifiedBlock(
            block1.clone().into(),
        ))
        .await
        .unwrap();
    timeout(
        CHAIN_TIP_UPDATE_WAIT_LIMIT,
        chain_tip_change.wait_for_tip_change(),
    )
    .await
    .expect("the chain tip changes after a block is committed")
    .expect("unexpected chain tip update failure");

    // Ignore all the previous network requests.
    while let Some(_request) = peer_set.try_next_request().await {}

    // Query the mempool to make it poll chain_tip_change
    mempool.dummy_call().await;

    // The reset cancelled the download, and the mempool retries it.
    let request = peer_set
        .try_next_request()
        .await
        .expect("unexpected missing mempool retry");
    assert_eq!(
        request.request(),
        &zebra_network::Request::TransactionsById(iter::once(txid).collect()),
    );
    assert_eq!(mempool.tx_downloads().in_flight(), 1);

    Ok(())
}

/// Check that a chain tip reset does not disable an already-active mempool when the
/// sync status says Zebra is far from the tip, and that pending transactions are still
/// requeued for download.
///
/// Regression test: the reset path used to re-initialise the active state through
/// `update_state()`, whose initial-activation gate refused to re-enable the mempool while
/// far-from-tip, silently leaving it disabled and dropping the collected retries.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_reset_keeps_active_state_when_sync_status_falls_behind() -> Result<(), Report> {
    // Use a configured Testnet where a network upgrade activates at height 2.
    //
    // The mempool resets when the chain tip reaches the block before a network
    // upgrade activation height, because that next height is what the next block
    // is verified against (see [`ChainTipChange::action`]).
    let network = ParametersBuilder::default()
        .with_slow_start_interval(zebra_chain::block::Height::MIN)
        .with_activation_heights(ConfiguredActivationHeights {
            before_overwinter: Some(1),
            overwinter: Some(2),
            sapling: Some(3),
            blossom: Some(4),
            heartwood: Some(5),
            canopy: Some(6),
            nu5: Some(7),
            nu6: Some(8),
            nu6_1: Some(9),
            nu6_2: Some(10),
            nu6_3: Some(11),
            nu7: Some(12),
            nu8: None,
        })
        .expect("activation heights are valid")
        .extend_funding_streams()
        .expect("halving height and funding stream address interval are valid")
        .to_network()
        .expect("configured network is valid");

    let genesis_block: Arc<Block> = zebra_test::vectors::BLOCK_TESTNET_GENESIS_BYTES
        .zcash_deserialize_into()
        .unwrap();
    let block1: Arc<Block> = zebra_test::vectors::BLOCK_TESTNET_1_BYTES
        .zcash_deserialize_into()
        .unwrap();
    let block2: Arc<Block> = zebra_test::vectors::BLOCK_TESTNET_2_BYTES
        .zcash_deserialize_into()
        .unwrap();

    // Don't commit the default mainnet genesis block; we commit Testnet blocks
    // instead.
    let (
        mut mempool,
        mut peer_set,
        mut state_service,
        mut chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, u64::MAX, false).await;

    // Commit the genesis block so the mempool can be enabled.
    state_service
        .ready()
        .await
        .unwrap()
        .call(zebra_state::Request::CommitCheckpointVerifiedBlock(
            genesis_block.clone().into(),
        ))
        .await
        .unwrap();
    chain_tip_change
        .wait_for_tip_change()
        .await
        .expect("unexpected chain tip update failure");

    // Enable the mempool now that there is a chain tip.
    mempool.enable(&mut recent_syncs).await;
    assert!(mempool.is_enabled());

    // Queue a transaction from block 2 for download. Block 2 is never committed,
    // so the transaction is never mined and the download can be retried after
    // the reset.
    let txid = block2.transactions[0].unmined_id();
    let response = mempool
        .ready()
        .await
        .unwrap()
        .call(Request::Queue(vec![txid.into()]))
        .await
        .unwrap();
    let queued_responses = match response {
        Response::Queued(queue_responses) => queue_responses,
        _ => unreachable!("will never happen in this test"),
    };
    assert_eq!(queued_responses.len(), 1);
    assert!(queued_responses[0].is_ok());
    assert_eq!(mempool.tx_downloads().in_flight(), 1);

    // Query the mempool to make it poll chain_tip_change.
    mempool.dummy_call().await;

    // Ignore all the previous network requests.
    while let Some(_request) = peer_set.try_next_request().await {}

    // Pretend sync status is far from tip, without polling the
    // mempool yet, so the reset and the far-from-tip status are observed in
    // the same `poll_ready()` call.
    SyncStatus::sync_far_from_tip(&mut recent_syncs);

    // Push block 1 to the state. Its next height (2) is the Overwinter
    // activation height, so this triggers a network-upgrade reset.
    state_service
        .ready()
        .await
        .unwrap()
        .call(zebra_state::Request::CommitCheckpointVerifiedBlock(
            block1.clone().into(),
        ))
        .await
        .unwrap();

    // Wait for the chain tip update.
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
        )
    }

    // Query the mempool to make it poll chain_tip_change and handle the reset.
    mempool.dummy_call().await;

    // The reset must not disable the already-active mempool, even though sync
    // status says Zebra is far from the tip.
    assert!(
        mempool.is_enabled(),
        "mempool must stay enabled through a chain tip reset while sync status is far \
         from tip"
    );

    // Check that the download was cancelled and the transaction was retried.
    let request = peer_set
        .try_next_request()
        .await
        .expect("unexpected missing mempool retry");

    assert_eq!(
        request.request(),
        &zebra_network::Request::TransactionsById(iter::once(txid).collect()),
    );
    assert_eq!(mempool.tx_downloads().in_flight(), 1);

    Ok(())
}

/// Check if a transaction that fails verification is rejected by the mempool.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_failed_verification_is_rejected() -> Result<(), Report> {
    // Using the mainnet for now
    let network = Network::Mainnet;

    let (
        mut mempool,
        _peer_set,
        _state_service,
        _chain_tip_change,
        mut tx_verifier,
        mut recent_syncs,
        mut mempool_transaction_receiver,
    ) = setup(&network, u64::MAX, true).await;

    // Get transactions to use in the test
    let mut unmined_transactions = network.unmined_transactions_in_blocks(1..=2);
    let rejected_tx = unmined_transactions.next().unwrap().clone();

    // Enable the mempool
    mempool.enable(&mut recent_syncs).await;

    // Queue first transaction for verification
    // (queue the transaction itself to avoid a download).
    let request = mempool
        .ready()
        .await
        .unwrap()
        .call(Request::Queue(vec![rejected_tx.transaction.clone().into()]));
    // Make the mock verifier return that the transaction is invalid.
    let verification = tx_verifier.expect_request_that(|_| true).map(|responder| {
        responder.respond(Err(TransactionError::BadBalance));
    });
    let (response, _) = futures::join!(request, verification);
    let queued_responses = match response.unwrap() {
        Response::Queued(queue_responses) => queue_responses,
        _ => unreachable!("will never happen in this test"),
    };
    // Check that the request was enqueued successfully.
    assert_eq!(queued_responses.len(), 1);
    assert!(queued_responses[0].is_ok());

    for _ in 0..2 {
        // Query the mempool just to poll it and make get the downloader/verifier result.
        mempool.dummy_call().await;
        // Sleep to avoid starvation and make sure the verification failure is picked up.
        time::sleep(time::Duration::from_millis(100)).await;
    }

    // Try to queue the same transaction by its ID and check if it's correctly
    // rejected.
    let response = mempool
        .ready()
        .await
        .unwrap()
        .call(Request::Queue(vec![rejected_tx.transaction.id.into()]))
        .await
        .unwrap();
    let queued_responses = match response {
        Response::Queued(queue_responses) => queue_responses,
        _ => unreachable!("will never happen in this test"),
    };
    assert_eq!(queued_responses.len(), 1);
    assert!(matches!(
        queued_responses
            .into_iter()
            .next()
            .unwrap()
            .unbox_mempool_error(),
        MempoolError::StorageExactTip(ExactTipRejectionError::FailedVerification(_))
    ));

    let mempool_change = timeout(Duration::from_secs(3), mempool_transaction_receiver.recv())
        .await
        .expect("should not timeout")
        .expect("recv should return Ok");

    assert_eq!(
        mempool_change,
        MempoolChange::invalidated([rejected_tx.transaction.id].into_iter().collect())
    );

    Ok(())
}

/// Regression test for #10689: `poll_ready()` must stay ready when the
/// `MempoolChange` broadcast channel has no subscribers.
///
/// The gossip and indexer tasks that consume the mempool change feed are
/// optional consumers, not preconditions for mempool operation. With zero
/// receivers, `broadcast::Sender::send` returns an error; propagating it out of
/// `poll_ready()` with `?` made Tower treat the mempool service as permanently
/// failed. This test builds a mempool with no change subscribers, drives a
/// `MempoolChange::invalidated` through `poll_ready()`, and asserts the service
/// does not fail.
#[tokio::test(flavor = "multi_thread")]
async fn poll_ready_succeeds_with_no_mempool_change_subscribers() -> Result<(), Report> {
    let network = Network::Mainnet;

    let mempool_config = mempool::Config {
        tx_cost_limit: u64::MAX,
        ..Default::default()
    };

    // `spawn_change_drain: false` leaves the returned receiver as the only
    // subscriber; dropping it below gives the channel zero receivers.
    let (
        mut mempool,
        _peer_set,
        _state_service,
        _chain_tip_change,
        mut tx_verifier,
        mut recent_syncs,
        mempool_transaction_receiver,
    ) = setup_with_mempool_config(&network, mempool_config, true, false).await;

    drop(mempool_transaction_receiver);

    let mut unmined_transactions = network.unmined_transactions_in_blocks(1..=2);
    let rejected_tx = unmined_transactions.next().unwrap().clone();

    mempool.enable(&mut recent_syncs).await;

    // Queue a transaction and make the verifier reject it, so a subsequent
    // `poll_ready()` emits a `MempoolChange::invalidated` on the empty channel.
    let request = mempool
        .ready()
        .await
        .unwrap()
        .call(Request::Queue(vec![rejected_tx.transaction.clone().into()]));
    let verification = tx_verifier.expect_request_that(|_| true).map(|responder| {
        responder.respond(Err(TransactionError::BadBalance));
    });
    let (response, _) = futures::join!(request, verification);
    assert!(matches!(response.unwrap(), Response::Queued(_)));

    // Poll the mempool so the invalidated change is sent with no subscribers.
    // Before the fix, the `?` on the zero-receiver send made `poll_ready()`
    // return an error at this point.
    for _ in 0..3 {
        assert!(
            mempool.ready().await.is_ok(),
            "poll_ready() must stay ready with no MempoolChange subscribers",
        );
        time::sleep(time::Duration::from_millis(100)).await;
    }

    // Confirm the invalidated path actually ran (so the test is not vacuous):
    // re-queueing the rejected transaction by ID now returns a
    // failed-verification rejection.
    let response = mempool
        .ready()
        .await
        .unwrap()
        .call(Request::Queue(vec![rejected_tx.transaction.id.into()]))
        .await
        .unwrap();
    let queued_responses = match response {
        Response::Queued(queue_responses) => queue_responses,
        _ => unreachable!("queue request returns a Queued response"),
    };
    assert_eq!(queued_responses.len(), 1);
    assert!(matches!(
        queued_responses
            .into_iter()
            .next()
            .unwrap()
            .unbox_mempool_error(),
        MempoolError::StorageExactTip(ExactTipRejectionError::FailedVerification(_))
    ));

    Ok(())
}

/// Verification wakes the idle mempool before the queue checker's backstop fires.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn verified_transaction_is_announced_without_the_queue_checker_rate_limit() {
    let network = Network::Mainnet;
    let (
        mut mempool,
        _peer_set,
        _state_service,
        _chain_tip_change,
        mut tx_verifier,
        mut recent_syncs,
        mut changes,
    ) = setup_with_mempool_config(&network, mempool::Config::default(), true, false).await;
    mempool.enable(&mut recent_syncs).await;

    let tx = network
        .unmined_transactions_in_blocks(1..=10)
        .next()
        .expect("mainnet test vectors contain transactions")
        .transaction;
    let queued = mempool
        .ready()
        .await
        .expect("the enabled mempool is ready")
        .call(Request::Queue(vec![tx.clone().into()]))
        .await
        .expect("the mempool accepts queue requests");
    assert!(matches!(queued, Response::Queued(_)));
    let verification = tx_verifier.expect_request_that(|_| true).await;

    // Start the backstop only after setup, so paused time cannot consume part of its delay.
    // From here until the announcement, only the queue checker can poll the mempool.
    let transaction_verified = mempool.transaction_verified.clone();
    let mempool = Buffer::new(BoxService::new(mempool), 1);
    let queue_checker = QueueChecker::spawn(mempool, transaction_verified);
    verification.respond(transaction::MempoolResponse::from(
        VerifiedUnminedTx::new(
            tx.clone(),
            Amount::try_from(1_000_000).expect("valid fee"),
            0,
            0,
            Arc::new(vec![]),
        )
        .expect("transaction passes ZIP-317 checks"),
    ));

    // Storage insertion publishes to this same channel for gossip and mining subscribers.
    let change = timeout(RATE_LIMIT_DELAY / 2, changes.recv())
        .await
        .expect("verification must wake the queue checker before its backstop")
        .expect("the mempool keeps the change channel open");
    assert_eq!(change, MempoolChange::added([tx.id].into_iter().collect()));
    queue_checker.abort();
}

/// Check if a transaction that fails download is _not_ rejected.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_failed_download_is_not_rejected() -> Result<(), Report> {
    // Using the mainnet for now
    let network = Network::Mainnet;

    let (
        mut mempool,
        mut peer_set,
        _state_service,
        _chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        mut mempool_transaction_receiver,
    ) = setup(&network, u64::MAX, true).await;

    // Get transactions to use in the test
    let mut unmined_transactions = network.unmined_transactions_in_blocks(1..=2);
    let rejected_valid_tx = unmined_transactions.next().unwrap().clone();

    // Enable the mempool
    mempool.enable(&mut recent_syncs).await;

    // Queue second transaction for download and verification.
    let request = mempool
        .ready()
        .await
        .unwrap()
        .call(Request::Queue(vec![rejected_valid_tx
            .transaction
            .id
            .into()]));
    // Make the mock peer set return that the download failed.
    let verification = peer_set
        .expect_request_that(|r| matches!(r, zn::Request::TransactionsById(_)))
        .map(|responder| {
            responder.respond(zn::Response::Transactions(vec![]));
        });
    let (response, _) = futures::join!(request, verification);
    let queued_responses = match response.unwrap() {
        Response::Queued(queue_responses) => queue_responses,
        _ => unreachable!("will never happen in this test"),
    };
    // Check that the request was enqueued successfully.
    assert_eq!(queued_responses.len(), 1);
    assert!(queued_responses[0].is_ok());

    for _ in 0..2 {
        // Query the mempool just to poll it and make get the downloader/verifier result.
        mempool.dummy_call().await;
        // Sleep to avoid starvation and make sure the download failure is picked up.
        time::sleep(time::Duration::from_millis(100)).await;
    }

    // Try to queue the same transaction by its ID and check if it's not being
    // rejected.
    let response = mempool
        .ready()
        .await
        .unwrap()
        .call(Request::Queue(vec![rejected_valid_tx
            .transaction
            .id
            .into()]))
        .await
        .unwrap();
    let queued_responses = match response {
        Response::Queued(queue_responses) => queue_responses,
        _ => unreachable!("will never happen in this test"),
    };
    assert_eq!(queued_responses.len(), 1);
    assert!(queued_responses[0].is_ok());

    let mempool_change = timeout(Duration::from_secs(3), mempool_transaction_receiver.recv())
        .await
        .expect("should not timeout")
        .expect("recv should return Ok");

    assert_eq!(
        mempool_change,
        MempoolChange::invalidated([rejected_valid_tx.transaction.id].into_iter().collect())
    );

    Ok(())
}

/// Queues `tx` in `mempool` for download and verification, and checks that the mempool queued it.
async fn queue_for_verification(mempool: &mut Mempool, tx: &Arc<Transaction>) {
    let response = mempool
        .ready()
        .await
        .unwrap()
        .call(Request::Queue(vec![tx.unmined_id().into()]))
        .await
        .unwrap();
    let Response::Queued(queued_responses) = response else {
        unreachable!("the mempool answers a queue request with its queue responses")
    };
    assert_eq!(queued_responses.len(), 1);
    assert!(queued_responses[0].is_ok());
}

/// Answers the mempool's download of `tx` from `peer_set`.
async fn answer_download(peer_set: &mut MockPeerSet, tx: &Arc<Transaction>) {
    peer_set
        .expect_request_that(|req| matches!(req, zn::Request::TransactionsById(_)))
        .map(|responder| {
            responder.respond(zn::Response::Transactions(vec![
                zn::InventoryResponse::Available((tx.clone().into(), None)),
            ]));
        })
        .await;
}

/// Answers the mempool's verification of a transaction from `tx_verifier`, with a dummy fee and
/// the signature operation counts `legacy_sigops` and `p2sh_sigops`. Returns the height that the
/// mempool verified the transaction for, and the verifier's answer.
async fn answer_verification(
    tx_verifier: &mut MockTxVerifier,
    legacy_sigops: u32,
    p2sh_sigops: u32,
) -> (Height, VerifiedUnminedTx) {
    let responder = tx_verifier.expect_request_that(|_| true).await;
    let height = responder.request().height;
    let transaction = responder.request().clone().transaction;
    let verified = VerifiedUnminedTx::new(
        transaction,
        Amount::try_from(1_000_000).expect("the fee is a valid amount"),
        legacy_sigops,
        p2sh_sigops,
        Arc::new(vec![]),
    )
    .expect("verification should pass");
    responder.respond(transaction::MempoolResponse::from(verified.clone()));
    (height, verified)
}

/// Check that transactions are re-verified if the tip changes
/// during verification.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_reverifies_after_tip_change() -> Result<(), Report> {
    let network = Network::Mainnet;

    let block1: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into()
        .unwrap();
    let block2: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_2_BYTES
        .zcash_deserialize_into()
        .unwrap();
    let block3: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_3_BYTES
        .zcash_deserialize_into()
        .unwrap();
    let block4: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_4_BYTES
        .zcash_deserialize_into()
        .unwrap();

    let (
        mut mempool,
        mut peer_set,
        mut state_service,
        mut chain_tip_change,
        mut tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, u64::MAX, true).await;

    // Enable the mempool
    mempool.enable(&mut recent_syncs).await;
    assert!(mempool.is_enabled());

    // Queue transaction from block 4 for download.
    // Blocks 1-3 are committed to the state below, so the transaction must come from a
    // later block, or it would be cancelled as a mined transaction instead of re-verified.
    let tx = block4.transactions[0].clone();
    queue_for_verification(&mut mempool, &tx).await;
    assert_eq!(mempool.tx_downloads().in_flight(), 1);

    // Verify the transaction

    answer_download(&mut peer_set, &tx).await;
    answer_verification(&mut tx_verifier, 0, 0).await;

    // Push blocks 1 and 2 to the state before the mempool polls its chain tip change
    // receiver again. The mempool then sees the tip jump from the genesis block to
    // block 2, skipping block 1, which must cancel all pending transaction downloads
    // with a `TipAction::Reset`.
    for block in [block1.clone(), block2.clone()] {
        state_service
            .ready()
            .await
            .unwrap()
            .call(zebra_state::Request::CommitCheckpointVerifiedBlock(
                block.into(),
            ))
            .await
            .unwrap();

        // Wait for the chain tip update without a timeout
        // (skipping the chain tip change here will fail the test)
        chain_tip_change
            .wait_for_tip_change()
            .await
            .expect("unexpected chain tip update failure");
    }

    // Query the mempool to make it poll chain_tip_change and try reverifying its state for the `TipAction::Reset`
    mempool.dummy_call().await;

    // Check that there is still an in-flight tx_download and that
    // no transactions were inserted in the mempool.
    assert_eq!(mempool.tx_downloads().in_flight(), 1);
    assert_eq!(mempool.storage().transaction_count(), 0);

    // Verify the transaction again

    answer_download(&mut peer_set, &tx).await;

    // Verify the transaction now that the mempool has already checked chain_tip_change
    answer_verification(&mut tx_verifier, 0, 0).await;

    // Push block 3 to the state. This will increase the tip height past the expected
    // tip height that the tx was verified at.
    state_service
        .ready()
        .await
        .unwrap()
        .call(zebra_state::Request::CommitCheckpointVerifiedBlock(
            block3.clone().into(),
        ))
        .await
        .unwrap();

    // Wait for the chain tip update without a timeout
    // (skipping the chain tip change here will fail the test)
    chain_tip_change
        .wait_for_tip_change()
        .await
        .expect("unexpected chain tip update failure");

    // Query the mempool to make it poll tx_downloads.pending and try reverifying transactions
    // because the tip height has changed.
    mempool.dummy_call().await;

    // Check that there is still an in-flight tx_download and that
    // no transactions were inserted in the mempool.
    assert_eq!(mempool.tx_downloads().in_flight(), 1);
    assert_eq!(mempool.storage().transaction_count(), 0);

    Ok(())
}

/// The mempool records the tip height it verified each transaction on, the height before the one
/// it verified the transaction for. The block verifier relies on this when it reuses the
/// mempool's verification.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_records_the_tip_height_each_transaction_was_verified_on() -> Result<(), Report> {
    let network = Network::Mainnet;

    let block1: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES.zcash_deserialize_into()?;
    let block4: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_4_BYTES.zcash_deserialize_into()?;

    let (
        mut mempool,
        mut peer_set,
        mut state_service,
        mut chain_tip_change,
        mut tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, u64::MAX, true).await;
    mempool.enable(&mut recent_syncs).await;

    // Move the tip to block 1, so that the recorded height isn't the genesis block's.
    state_service
        .ready()
        .await
        .unwrap()
        .call(zebra_state::Request::CommitCheckpointVerifiedBlock(
            block1.into(),
        ))
        .await
        .unwrap();
    chain_tip_change
        .wait_for_tip_change()
        .await
        .expect("unexpected chain tip update failure");
    mempool.dummy_call().await;

    // A transaction from a later block, so that the tip doesn't mine it.
    let tx = block4.transactions[0].clone();
    queue_for_verification(&mut mempool, &tx).await;
    answer_download(&mut peer_set, &tx).await;
    // Signature operation counts, which the stored entry must keep.
    let (verification_height, verified) = answer_verification(&mut tx_verifier, 3, 2).await;

    // The mempool stores the verified transaction when it next checks its downloads.
    timeout(Duration::from_secs(10), async {
        while mempool.storage().transaction_count() == 0 {
            mempool.dummy_call().await;
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the mempool stores the verified transaction");

    assert_eq!(verification_height, Height(2), "the next block's height");
    let stored = &mempool.storage().transactions()[&tx.hash()];
    assert_eq!(
        stored.height,
        Some(verification_height.previous()?),
        "the tip height the transaction was verified on",
    );
    // The block verifier adds the stored fee and signature operation counts to a block's totals,
    // so the mempool stores the verifier's output unmodified, apart from the time and height.
    assert_eq!(
        *stored,
        VerifiedUnminedTx {
            time: stored.time,
            height: stored.height,
            ..verified
        },
    );

    Ok(())
}

/// Checks that the mempool service responds to AwaitOutput requests after verifying transactions
/// that create those outputs, or immediately if the outputs had been created by transaction that
/// are already in the mempool.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_responds_to_await_output() -> Result<(), Report> {
    let network = Network::Mainnet;

    let (
        mut mempool,
        _peer_set,
        _state_service,
        _chain_tip_change,
        mut tx_verifier,
        mut recent_syncs,
        mut mempool_transaction_receiver,
    ) = setup(&network, u64::MAX, true).await;
    mempool.enable(&mut recent_syncs).await;

    let verified_unmined_tx = network
        .unmined_transactions_in_blocks(1..=10)
        .find(|tx| !tx.transaction.transaction.outputs().is_empty())
        .expect("should have at least 1 tx with transparent outputs");

    let unmined_tx = verified_unmined_tx.transaction.clone();
    let unmined_tx_id = unmined_tx.id;
    let output_index = 0;
    let outpoint = OutPoint::from_usize(unmined_tx.id.mined_id(), output_index);
    let expected_output = unmined_tx
        .transaction
        .outputs()
        .get(output_index)
        .expect("already checked that tx has outputs")
        .clone();

    // Call mempool with an AwaitOutput request

    let request = Request::AwaitOutput(outpoint);
    let await_output_response_fut = mempool.ready().await.unwrap().call(request);

    // Queue the transaction with the pending output to be added to the mempool

    let request = Request::Queue(vec![Gossip::Tx(unmined_tx)]);
    let queue_response_fut = mempool.ready().await.unwrap().call(request);
    let mock_verify_tx_fut = tx_verifier.expect_request_that(|_| true).map(|responder| {
        responder.respond(transaction::MempoolResponse {
            transaction: verified_unmined_tx,
            spent_mempool_outpoints: Vec::new(),
        });
    });

    let (response, _) = futures::join!(queue_response_fut, mock_verify_tx_fut);
    let Response::Queued(mut results) = response.expect("response should be Ok") else {
        panic!("wrong response from mempool to Queued request");
    };

    let mut result_rx = results.remove(0).expect("should pass initial checks");
    assert!(results.is_empty(), "should have 1 result for 1 queued tx");

    // Drive the unbuffered mempool when its download task wakes us, until insertion completes.
    let verification_result = futures::future::poll_fn(|cx| {
        futures::ready!(mempool.poll_ready(cx)).expect("polling mempool should succeed");
        result_rx.poll_unpin(cx)
    });

    tokio::time::timeout(Duration::from_secs(10), verification_result)
        .await
        .expect("should not time out")
        .expect("mempool tx verification result channel should not be closed")
        .expect("mocked verification should be successful");

    assert_eq!(
        mempool.storage().transaction_count(),
        1,
        "should have 1 transaction in mempool's verified set"
    );

    assert_eq!(
        mempool.storage().created_output(&outpoint),
        Some(transparent::CreatedOutput::Legacy(expected_output.clone())),
        "created output should match expected output"
    );

    // Check that the AwaitOutput request has been responded to after the relevant tx was added to the verified set

    let response_fut = tokio::time::timeout(Duration::from_secs(30), await_output_response_fut);
    let response = response_fut
        .await
        .expect("should not time out")
        .expect("should not return RecvError");

    let Response::UnspentOutput(response) = response else {
        panic!("wrong response from mempool to AwaitOutput request");
    };

    assert_eq!(
        response,
        transparent::CreatedOutput::Legacy(expected_output.clone()),
        "AwaitOutput response should match expected output"
    );

    // Check that the mempool responds to AwaitOutput requests correctly when the outpoint is already in its `created_outputs` collection too.

    let request = Request::AwaitOutput(outpoint);
    let await_output_response_fut = mempool.ready().await.unwrap().call(request);
    let response_fut = tokio::time::timeout(Duration::from_secs(30), await_output_response_fut);
    let response = response_fut
        .await
        .expect("should not time out")
        .expect("should not return RecvError");

    let Response::UnspentOutput(response) = response else {
        panic!("wrong response from mempool to AwaitOutput request");
    };

    assert_eq!(
        response,
        transparent::CreatedOutput::Legacy(expected_output),
        "AwaitOutput response should match expected output"
    );

    let mempool_change = timeout(Duration::from_secs(3), mempool_transaction_receiver.recv())
        .await
        .expect("should not timeout")
        .expect("recv should return Ok");

    assert_eq!(
        mempool_change,
        MempoolChange::added([unmined_tx_id].into_iter().collect())
    );

    Ok(())
}

/// Check that verified transactions are rejected if non-standard
#[tokio::test(flavor = "multi_thread")]
async fn mempool_reject_non_standard() -> Result<(), Report> {
    let network = Network::Mainnet;

    let mut last_transaction = network
        .unmined_transactions_in_blocks(1..=10)
        .next()
        .expect("missing transaction");

    last_transaction.height = Some(Height(100_000));

    // Modify the transaction to make it non-standard.
    // This is done by replacing its outputs with a dust output.
    let mut tx = last_transaction.transaction.transaction.clone();
    let tx_mut = Arc::make_mut(&mut tx);
    tx_mut.set_outputs(vec![transparent::Output {
        value: Amount::new(10), // this is below the dust threshold
        lock_script: p2pkh_script([0u8; 20]),
    }]);
    last_transaction.transaction.transaction = tx;

    // Set cost limit to the cost of the transaction we will try to insert.
    let cost_limit = last_transaction.cost();

    let (
        mut service,
        _peer_set,
        _state_service,
        _chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, cost_limit, true).await;

    // Enable the mempool
    service.enable(&mut recent_syncs).await;

    // Insert the modified transaction into the mempool storage.
    // Expect insertion to fail for non-standard transaction.
    let insert_err = service
        .storage()
        .insert(last_transaction.clone(), Vec::new(), None)
        .expect_err("expected insert to fail for non-standard tx");

    assert_eq!(
        insert_err,
        MempoolError::NonStandardTransaction(storage::NonStandardTransactionError::IsDust)
    );

    Ok(())
}

/// Check that standard OP_RETURN outputs are accepted when datacarrier is enabled.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_accept_standard_op_return() -> Result<(), Report> {
    let network = Network::Mainnet;

    let mut last_transaction = network
        .unmined_transactions_in_blocks(1..=10)
        .next()
        .expect("missing transaction");

    last_transaction.height = Some(Height(100_000));

    let mut tx = last_transaction.transaction.transaction.clone();
    let tx_mut = Arc::make_mut(&mut tx);
    tx_mut.set_outputs(vec![transparent::Output {
        value: Amount::new(0),
        lock_script: op_return_script(&[0x01]),
    }]);
    last_transaction.transaction.transaction = tx;

    let cost_limit = last_transaction.cost();

    let (
        mut service,
        _peer_set,
        _state_service,
        _chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, cost_limit, true).await;

    service.enable(&mut recent_syncs).await;

    service
        .storage()
        .insert(last_transaction.clone(), Vec::new(), None)?;

    Ok(())
}

/// Check that oversized OP_RETURN scripts are rejected.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_reject_op_return_too_large() -> Result<(), Report> {
    let network = Network::Mainnet;

    let mut last_transaction = network
        .unmined_transactions_in_blocks(1..=10)
        .next()
        .expect("missing transaction");

    last_transaction.height = Some(Height(100_000));

    let mut tx = last_transaction.transaction.transaction.clone();
    let tx_mut = Arc::make_mut(&mut tx);
    tx_mut.set_outputs(vec![transparent::Output {
        value: Amount::new(0),
        lock_script: op_return_script(&[0x03]),
    }]);
    last_transaction.transaction.transaction = tx;

    let cost_limit = last_transaction.cost();
    // Shrink the OP_RETURN size limit to trigger the oversized rejection path.
    let mempool_config = mempool::Config {
        tx_cost_limit: cost_limit,
        max_datacarrier_bytes: Some(2),
        ..Default::default()
    };

    let (
        mut service,
        _peer_set,
        _state_service,
        _chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup_with_mempool_config(&network, mempool_config, true, true).await;

    service.enable(&mut recent_syncs).await;

    let insert_err = service
        .storage()
        .insert(last_transaction.clone(), Vec::new(), None)
        .expect_err("expected insert to fail for non-standard tx");

    assert_eq!(
        insert_err,
        MempoolError::NonStandardTransaction(
            storage::NonStandardTransactionError::DataCarrierTooLarge
        )
    );

    Ok(())
}

/// Check that multiple OP_RETURN outputs are rejected.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_reject_multi_op_return() -> Result<(), Report> {
    let network = Network::Mainnet;

    let mut last_transaction = network
        .unmined_transactions_in_blocks(1..=10)
        .next()
        .expect("missing transaction");

    last_transaction.height = Some(Height(100_000));

    let mut tx = last_transaction.transaction.transaction.clone();
    let tx_mut = Arc::make_mut(&mut tx);
    tx_mut.set_outputs(vec![
        transparent::Output {
            value: Amount::new(0),
            lock_script: op_return_script(&[0x04]),
        },
        transparent::Output {
            value: Amount::new(0),
            lock_script: op_return_script(&[0x05]),
        },
    ]);
    last_transaction.transaction.transaction = tx;

    let cost_limit = last_transaction.cost();

    let (
        mut service,
        _peer_set,
        _state_service,
        _chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, cost_limit, true).await;

    service.enable(&mut recent_syncs).await;

    let insert_err = service
        .storage()
        .insert(last_transaction.clone(), Vec::new(), None)
        .expect_err("expected insert to fail for non-standard tx");

    assert_eq!(
        insert_err,
        MempoolError::NonStandardTransaction(storage::NonStandardTransactionError::MultiOpReturn)
    );

    Ok(())
}

/// Check that non-standard scriptPubKeys are rejected.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_reject_non_standard_scriptpubkey() -> Result<(), Report> {
    let network = Network::Mainnet;

    let mut last_transaction = network
        .unmined_transactions_in_blocks(1..=10)
        .next()
        .expect("missing transaction");

    last_transaction.height = Some(Height(100_000));

    let mut tx = last_transaction.transaction.transaction.clone();
    let tx_mut = Arc::make_mut(&mut tx);
    tx_mut.set_outputs(vec![transparent::Output {
        value: Amount::new(1000),
        lock_script: transparent::Script::new(&[0x00]),
    }]);
    last_transaction.transaction.transaction = tx;

    let cost_limit = last_transaction.cost();

    let (
        mut service,
        _peer_set,
        _state_service,
        _chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, cost_limit, true).await;

    service.enable(&mut recent_syncs).await;

    let insert_err = service
        .storage()
        .insert(last_transaction.clone(), Vec::new(), None)
        .expect_err("expected insert to fail for non-standard tx");

    assert_eq!(
        insert_err,
        MempoolError::NonStandardTransaction(
            storage::NonStandardTransactionError::ScriptPubKeyNonStandard
        )
    );

    Ok(())
}

/// Check that bare multisig outputs are rejected.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_reject_bare_multisig() -> Result<(), Report> {
    let network = Network::Mainnet;

    let mut last_transaction = network
        .unmined_transactions_in_blocks(1..=10)
        .next()
        .expect("missing transaction");

    last_transaction.height = Some(Height(100_000));

    let mut tx = last_transaction.transaction.transaction.clone();
    let tx_mut = Arc::make_mut(&mut tx);
    tx_mut.set_outputs(vec![transparent::Output {
        value: Amount::new(1000),
        lock_script: multisig_script(1, 1),
    }]);
    last_transaction.transaction.transaction = tx;

    let cost_limit = last_transaction.cost();

    let (
        mut service,
        _peer_set,
        _state_service,
        _chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, cost_limit, true).await;

    service.enable(&mut recent_syncs).await;

    let insert_err = service
        .storage()
        .insert(last_transaction.clone(), Vec::new(), None)
        .expect_err("expected insert to fail for non-standard tx");

    assert_eq!(
        insert_err,
        MempoolError::NonStandardTransaction(storage::NonStandardTransactionError::BareMultiSig)
    );

    Ok(())
}

/// Check that oversized bare multisig outputs are rejected as non-standard.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_reject_large_multisig() -> Result<(), Report> {
    let network = Network::Mainnet;

    let mut last_transaction = network
        .unmined_transactions_in_blocks(1..=10)
        .next()
        .expect("missing transaction");

    last_transaction.height = Some(Height(100_000));

    let mut tx = last_transaction.transaction.transaction.clone();
    let tx_mut = Arc::make_mut(&mut tx);
    tx_mut.set_outputs(vec![transparent::Output {
        value: Amount::new(1000),
        lock_script: multisig_script(1, 4),
    }]);
    last_transaction.transaction.transaction = tx;

    let cost_limit = last_transaction.cost();

    let (
        mut service,
        _peer_set,
        _state_service,
        _chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, cost_limit, true).await;

    service.enable(&mut recent_syncs).await;

    let insert_err = service
        .storage()
        .insert(last_transaction.clone(), Vec::new(), None)
        .expect_err("expected insert to fail for non-standard tx");

    assert_eq!(
        insert_err,
        MempoolError::NonStandardTransaction(
            storage::NonStandardTransactionError::ScriptPubKeyNonStandard
        )
    );

    Ok(())
}

/// Check that oversized scriptSig inputs are rejected.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_reject_large_scriptsig() -> Result<(), Report> {
    let network = Network::Mainnet;

    let mut last_transaction = pick_transaction_with_prevout(&network);

    last_transaction.height = Some(Height(100_000));

    let mut tx = last_transaction.transaction.transaction.clone();
    let tx_mut = Arc::make_mut(&mut tx);
    set_first_prevout_unlock_script(tx_mut, transparent::Script::new(&vec![0u8; 1651]));
    last_transaction.transaction.transaction = tx;

    let cost_limit = last_transaction.cost();

    let (
        mut service,
        _peer_set,
        _state_service,
        _chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, cost_limit, true).await;

    service.enable(&mut recent_syncs).await;

    let insert_err = service
        .storage()
        .insert(last_transaction.clone(), Vec::new(), None)
        .expect_err("expected insert to fail for non-standard tx");

    assert_eq!(
        insert_err,
        MempoolError::NonStandardTransaction(
            storage::NonStandardTransactionError::ScriptSigTooLarge
        )
    );

    Ok(())
}

/// Check that non-push-only scriptSig inputs are rejected.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_reject_non_push_only_scriptsig() -> Result<(), Report> {
    let network = Network::Mainnet;

    let mut last_transaction = pick_transaction_with_prevout(&network);

    last_transaction.height = Some(Height(100_000));

    let mut tx = last_transaction.transaction.transaction.clone();
    let tx_mut = Arc::make_mut(&mut tx);
    set_first_prevout_unlock_script(tx_mut, transparent::Script::new(&[0xac]));
    last_transaction.transaction.transaction = tx;

    let cost_limit = last_transaction.cost();

    let (
        mut service,
        _peer_set,
        _state_service,
        _chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, cost_limit, true).await;

    service.enable(&mut recent_syncs).await;

    let insert_err = service
        .storage()
        .insert(last_transaction.clone(), Vec::new(), None)
        .expect_err("expected insert to fail for non-standard tx");

    assert_eq!(
        insert_err,
        MempoolError::NonStandardTransaction(
            storage::NonStandardTransactionError::ScriptSigNotPushOnly
        )
    );

    Ok(())
}

/// Check that transactions with too many sigops are rejected.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_reject_too_many_sigops() -> Result<(), Report> {
    let network = Network::Mainnet;

    let mut last_transaction = network
        .unmined_transactions_in_blocks(1..=10)
        .next()
        .expect("missing transaction");

    last_transaction.height = Some(Height(100_000));

    // Set the legacy sigop count above the MAX_STANDARD_TX_SIGOPS limit of 4000.
    last_transaction.legacy_sigop_count = 4001;

    let cost_limit = last_transaction.cost();

    let (
        mut service,
        _peer_set,
        _state_service,
        _chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, cost_limit, true).await;

    service.enable(&mut recent_syncs).await;

    let insert_err = service
        .storage()
        .insert(last_transaction.clone(), Vec::new(), None)
        .expect_err("expected insert to fail for too many sigops");

    assert_eq!(
        insert_err,
        MempoolError::NonStandardTransaction(storage::NonStandardTransactionError::TooManySigops)
    );

    Ok(())
}

/// Check that transactions with non-standard inputs (non-standard spent output script)
/// are rejected.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_reject_non_standard_inputs() -> Result<(), Report> {
    let network = Network::Mainnet;

    // Use a transaction that has at least one transparent PrevOut input.
    let mut last_transaction = pick_transaction_with_prevout(&network);

    last_transaction.height = Some(Height(100_000));

    // Provide a non-standard spent output script so are_inputs_standard() returns false.
    // Use a script that doesn't match any known template (OP_1 OP_2 OP_ADD).
    let non_standard_script = transparent::Script::new(&[0x51, 0x52, 0x93]);
    let non_standard_output = transparent::Output {
        value: 0u64.try_into().unwrap(),
        lock_script: non_standard_script,
    };
    // Provide one spent output per transparent input (including coinbase inputs in the count,
    // since are_inputs_standard expects spent_outputs.len() == tx.inputs().len()).
    let input_count = last_transaction.transaction.transaction.inputs().len();
    last_transaction.spent_outputs = std::sync::Arc::new(vec![non_standard_output; input_count]);

    let cost_limit = last_transaction.cost();

    let (
        mut service,
        _peer_set,
        _state_service,
        _chain_tip_change,
        _tx_verifier,
        mut recent_syncs,
        _mempool_transaction_receiver,
    ) = setup(&network, cost_limit, true).await;

    service.enable(&mut recent_syncs).await;

    let insert_err = service
        .storage()
        .insert(last_transaction.clone(), Vec::new(), None)
        .expect_err("expected insert to fail for non-standard inputs");

    assert_eq!(
        insert_err,
        MempoolError::NonStandardTransaction(
            storage::NonStandardTransactionError::NonStandardInputs
        )
    );

    Ok(())
}

fn op_return_script(data: &[u8]) -> transparent::Script {
    // Build a minimal OP_RETURN script using small pushdata (<= 75 bytes).
    assert!(data.len() <= 75, "test helper only supports small pushdata");

    let mut bytes = Vec::with_capacity(2 + data.len());
    bytes.push(0x6a);
    bytes.push(data.len() as u8);
    bytes.extend_from_slice(data);
    transparent::Script::new(&bytes)
}

fn multisig_script(required: u8, key_count: usize) -> transparent::Script {
    // Construct a bare multisig output: OP_M <pubkeys> OP_N OP_CHECKMULTISIG.
    assert!(required >= 1 && required <= key_count as u8);
    assert!(key_count <= 16);

    let mut bytes = Vec::new();
    bytes.push(op_n(required));

    for i in 0..key_count {
        bytes.push(33u8);
        let mut pubkey = vec![0u8; 33];
        pubkey[0] = 0x02;
        pubkey[1] = i as u8;
        bytes.extend_from_slice(&pubkey);
    }

    bytes.push(op_n(key_count as u8));
    bytes.push(0xae);

    transparent::Script::new(&bytes)
}

fn p2pkh_script(pubkey_hash: [u8; 20]) -> transparent::Script {
    let mut bytes = Vec::with_capacity(25);
    bytes.push(0x76);
    bytes.push(0xa9);
    bytes.push(20);
    bytes.extend_from_slice(&pubkey_hash);
    bytes.push(0x88);
    bytes.push(0xac);
    transparent::Script::new(&bytes)
}

fn op_n(n: u8) -> u8 {
    if n == 0 {
        0x00
    } else {
        0x50 + n
    }
}

fn set_first_prevout_unlock_script(tx: &mut Transaction, script: transparent::Script) {
    // Rebuild the transaction with modified inputs.
    let mut inputs = tx.inputs();
    let mut modified = false;
    for input in &mut inputs {
        if let transparent::Input::PrevOut { unlock_script, .. } = input {
            *unlock_script = script.clone();
            modified = true;
            break;
        }
    }
    if !modified {
        panic!("missing prevout input");
    }
    *tx = tx.clone().with_transparent_inputs(inputs);
}

fn pick_transaction_with_prevout(network: &Network) -> VerifiedUnminedTx {
    network
        .unmined_transactions_in_blocks(..)
        .find(|transaction| {
            transaction
                .transaction
                .transaction
                .inputs()
                .iter()
                .any(|input| matches!(input, transparent::Input::PrevOut { .. }))
        })
        .expect("missing non-coinbase transaction")
}

/// Create a new [`Mempool`] instance using mocked services.
async fn setup(
    network: &Network,
    tx_cost_limit: u64,
    should_commit_genesis_block: bool,
) -> (
    Mempool,
    MockPeerSet,
    StateService,
    ChainTipChange,
    MockTxVerifier,
    RecentSyncLengths,
    tokio::sync::broadcast::Receiver<MempoolChange>,
) {
    let mempool_config = mempool::Config {
        tx_cost_limit,
        ..Default::default()
    };

    setup_with_mempool_config(network, mempool_config, should_commit_genesis_block, true).await
}

async fn setup_with_mempool_config(
    network: &Network,
    mempool_config: mempool::Config,
    should_commit_genesis_block: bool,
    spawn_change_drain: bool,
) -> (
    Mempool,
    MockPeerSet,
    StateService,
    ChainTipChange,
    MockTxVerifier,
    RecentSyncLengths,
    tokio::sync::broadcast::Receiver<MempoolChange>,
) {
    setup_with_shielded_pool_freezes(
        network,
        mempool_config,
        should_commit_genesis_block,
        spawn_change_drain,
        ShieldedPoolFreezes::builtin(network),
    )
    .await
}

/// Sets up the mempool like [`setup_with_mempool_config`], with a state that applies
/// `shielded_pool_freezes`.
async fn setup_with_shielded_pool_freezes(
    network: &Network,
    mempool_config: mempool::Config,
    should_commit_genesis_block: bool,
    spawn_change_drain: bool,
    shielded_pool_freezes: ShieldedPoolFreezes,
) -> (
    Mempool,
    MockPeerSet,
    StateService,
    ChainTipChange,
    MockTxVerifier,
    RecentSyncLengths,
    tokio::sync::broadcast::Receiver<MempoolChange>,
) {
    let peer_set = MockService::build().for_unit_tests();

    // UTXO verification doesn't matter here.
    let state_config = StateConfig::ephemeral();
    let (state, _read_only_state_service, latest_chain_tip, mut chain_tip_change) =
        zebra_state::init(state_config, network, Height::MAX, shielded_pool_freezes, 0).await;
    let mut state_service = ServiceBuilder::new().buffer(10).service(state);

    let tx_verifier = MockService::build().for_unit_tests();

    let (sync_status, recent_syncs) = SyncStatus::new();
    let (misbehavior_tx, _misbehavior_rx) = tokio::sync::mpsc::channel(1);
    let (mut mempool, mempool_transaction_subscriber, _transaction_verified) = Mempool::new(
        network,
        &mempool_config,
        Buffer::new(BoxService::new(peer_set.clone()), 1),
        state_service.clone(),
        Buffer::new(BoxService::new(tx_verifier.clone()), 1),
        sync_status,
        latest_chain_tip,
        chain_tip_change.clone(),
        misbehavior_tx,
    );
    mempool.skip_tip_age_check();

    // Keep the change feed drained in the background so tests that ignore it
    // don't leave the broadcast channel without receivers (which would make
    // `broadcast::Sender::send` fail). Tests that specifically need a channel
    // with no subscribers pass `spawn_change_drain: false`.
    if spawn_change_drain {
        let mut mempool_transaction_receiver = mempool_transaction_subscriber.subscribe();
        tokio::spawn(async move { while mempool_transaction_receiver.recv().await.is_ok() {} });
    }

    if should_commit_genesis_block {
        let genesis_block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES
            .zcash_deserialize_into()
            .unwrap();

        // Push the genesis block to the state
        state_service
            .ready()
            .await
            .unwrap()
            .call(zebra_state::Request::CommitCheckpointVerifiedBlock(
                genesis_block.clone().into(),
            ))
            .await
            .unwrap();

        // Wait for the chain tip update without a timeout
        chain_tip_change
            .wait_for_tip_change()
            .await
            .expect("unexpected chain tip update failure");
    }

    (
        mempool,
        peer_set,
        state_service,
        chain_tip_change,
        tx_verifier,
        recent_syncs,
        mempool_transaction_subscriber.subscribe(),
    )
}

/// Regression test for GHSA-65jj-fmw8-468q.
///
/// Before the fix, when the outer `tokio::time::timeout(RATE_LIMIT_DELAY, ..)`
/// wrapping mempool tx verification fired, `Downloads::poll_next` propagated
/// the `Elapsed` error without dropping the corresponding `cancel_handles`
/// entry. Each retained entry held a full `Gossip::Tx(UnminedTx)`, was never
/// garbage-collected (since `cancel(mined_ids)` only matches mined txids),
/// and the structure grew without bound under sustained adversarial input.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn cancel_handles_drained_after_verification_timeout() {
    use futures::stream::StreamExt;
    use tower::timeout::Timeout;
    use zebra_node_services::mempool::Gossip;

    use crate::components::mempool::{
        crawler::RATE_LIMIT_DELAY,
        downloads::{Downloads, TRANSACTION_DOWNLOAD_TIMEOUT, TRANSACTION_VERIFY_TIMEOUT},
    };

    let _init_guard = zebra_test::init();

    let peer_set: MockPeerSet = MockService::build().for_unit_tests();
    let state: MockService<zs::Request, zs::Response, PanicAssertion> =
        MockService::build().for_unit_tests();
    let tx_verifier: MockTxVerifier = MockService::build().for_unit_tests();

    let mut downloads = Box::pin(Downloads::new(
        Timeout::new(peer_set, TRANSACTION_DOWNLOAD_TIMEOUT),
        Timeout::new(tx_verifier, TRANSACTION_VERIFY_TIMEOUT),
        state,
        Arc::new(Notify::new()),
    ));

    let mut iter = Network::Mainnet.unmined_transactions_in_blocks(1..=10);
    let v1 = iter.next().expect("vector tx 1").transaction;
    let v2 = iter.next().expect("vector tx 2").transaction;
    let v3 = iter.next().expect("vector tx 3").transaction;

    downloads
        .as_mut()
        .download_if_needed_and_verify(Gossip::Tx(v1), None, None)
        .expect("queue tx 1");
    downloads
        .as_mut()
        .download_if_needed_and_verify(Gossip::Tx(v2), None, None)
        .expect("queue tx 2");
    downloads
        .as_mut()
        .download_if_needed_and_verify(Gossip::Tx(v3), None, None)
        .expect("queue tx 3");

    assert_eq!(downloads.in_flight(), 3);
    assert_eq!(downloads.transaction_requests().count(), 3);

    // Advance past the RATE_LIMIT_DELAY so every spawned task hits the
    // outer timeout. We don't service the mocked state/network/verifier,
    // so verification never makes progress and the timeout deterministically
    // fires.
    time::advance(RATE_LIMIT_DELAY + Duration::from_secs(5)).await;
    tokio::task::yield_now().await;

    let mut elapsed_count = 0usize;
    for _ in 0..3 {
        match downloads.as_mut().next().await {
            Some(Err(_)) => elapsed_count += 1,
            Some(Ok(other)) => panic!(
                "expected Err(Elapsed); got Ok with inner is_ok={}",
                other.is_ok()
            ),
            None => panic!("Downloads stream ended before all tasks resolved"),
        }
    }
    assert_eq!(
        elapsed_count, 3,
        "all 3 tasks should have hit RATE_LIMIT_DELAY"
    );
    assert_eq!(downloads.in_flight(), 0, "pending should be drained");

    let leaked = downloads.transaction_requests().count();
    assert_eq!(
        leaked, 0,
        "regression GHSA-65jj-fmw8-468q: cancel_handles must be drained after timeout"
    );
}

/// Regression test for #10684: the mempool verification-timeout path must
/// release the per-peer queue slot, not just remove the cancel handle.
///
/// Before the fix, a peer whose `MAX_INBOUND_CONCURRENCY_PER_PEER` transactions
/// all hit the verification timeout kept its per-peer count pinned at the cap
/// even though no tasks remained, so any further transaction from that source
/// was rejected with `FullQueue`.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn verification_timeout_releases_peer_slot() {
    use std::net::SocketAddr;

    use futures::stream::StreamExt;
    use tower::timeout::Timeout;
    use zebra_node_services::mempool::Gossip;

    use crate::components::mempool::{
        crawler::RATE_LIMIT_DELAY,
        downloads::{
            Downloads, MAX_INBOUND_CONCURRENCY_PER_PEER, TRANSACTION_DOWNLOAD_TIMEOUT,
            TRANSACTION_VERIFY_TIMEOUT,
        },
    };

    let _init_guard = zebra_test::init();

    let peer_set: MockPeerSet = MockService::build().for_unit_tests();
    let state: MockService<zs::Request, zs::Response, PanicAssertion> =
        MockService::build().for_unit_tests();
    let tx_verifier: MockTxVerifier = MockService::build().for_unit_tests();

    let mut downloads = Box::pin(Downloads::new(
        Timeout::new(peer_set, TRANSACTION_DOWNLOAD_TIMEOUT),
        Timeout::new(tx_verifier, TRANSACTION_VERIFY_TIMEOUT),
        state,
        Arc::new(Notify::new()),
    ));

    let source: SocketAddr = "127.0.0.1:8233".parse().expect("valid socket addr");

    let mut iter = Network::Mainnet.unmined_transactions_in_blocks(1..=10);

    // Fill the per-peer slot with `MAX_INBOUND_CONCURRENCY_PER_PEER` peer-sourced
    // transactions from a single source.
    for i in 0..MAX_INBOUND_CONCURRENCY_PER_PEER {
        let tx = iter.next().expect("enough vector txs").transaction;
        downloads
            .as_mut()
            .download_if_needed_and_verify(Gossip::Tx(tx), Some(source), None)
            .unwrap_or_else(|e| panic!("queue tx {i} failed: {e:?}"));
    }

    assert_eq!(downloads.in_flight(), MAX_INBOUND_CONCURRENCY_PER_PEER);

    // Advance past `RATE_LIMIT_DELAY` so every spawned task hits the verification
    // timeout (the mocked services never make progress).
    time::advance(RATE_LIMIT_DELAY + Duration::from_secs(5)).await;
    tokio::task::yield_now().await;

    for _ in 0..MAX_INBOUND_CONCURRENCY_PER_PEER {
        match downloads.as_mut().next().await {
            Some(Err(_)) => {}
            Some(Ok(_)) => panic!("expected a verification timeout error"),
            None => panic!("Downloads stream ended before all tasks resolved"),
        }
    }

    assert_eq!(downloads.in_flight(), 0, "pending should be drained");
    assert_eq!(
        downloads.transaction_requests().count(),
        0,
        "cancel_handles must be drained after timeout (GHSA-65jj)"
    );

    // The per-peer slots must have been released: a further transaction from the
    // same source must queue successfully. Before the fix this returned
    // `FullQueue` because the timeout path never released the slots.
    let tx = iter.next().expect("enough vector txs").transaction;
    downloads
        .as_mut()
        .download_if_needed_and_verify(Gossip::Tx(tx), Some(source), None)
        .expect("a further transaction from the same source should queue after slots are freed");
}

/// Regression test for #10685: the mempool per-peer download cap must be keyed
/// on the peer's `IpAddr`, not the full `SocketAddr`.
///
/// The `source` is a transient `(IP, ephemeral port)`, so keying on the whole
/// `SocketAddr` gave every connection from one host its own budget. Two sources
/// with the same IP and different ports must share a single
/// `MAX_INBOUND_CONCURRENCY_PER_PEER` bucket.
#[tokio::test(flavor = "current_thread")]
async fn per_peer_cap_is_keyed_on_ip_not_socket_addr() {
    use std::net::SocketAddr;

    use tower::timeout::Timeout;
    use zebra_node_services::mempool::Gossip;

    use crate::components::mempool::downloads::{
        Downloads, MAX_INBOUND_CONCURRENCY_PER_PEER, TRANSACTION_DOWNLOAD_TIMEOUT,
        TRANSACTION_VERIFY_TIMEOUT,
    };

    let _init_guard = zebra_test::init();

    let peer_set: MockPeerSet = MockService::build().for_unit_tests();
    let state: MockService<zs::Request, zs::Response, PanicAssertion> =
        MockService::build().for_unit_tests();
    let tx_verifier: MockTxVerifier = MockService::build().for_unit_tests();

    let mut downloads = std::pin::pin!(Downloads::new(
        Timeout::new(peer_set, TRANSACTION_DOWNLOAD_TIMEOUT),
        Timeout::new(tx_verifier, TRANSACTION_VERIFY_TIMEOUT),
        state,
        Arc::new(Notify::new()),
    ));

    let mut iter = Network::Mainnet.unmined_transactions_in_blocks(1..=10);

    // Fill the per-host budget from one `(IP, port)`.
    let first: SocketAddr = "127.0.0.1:8233".parse().expect("valid socket addr");
    for i in 0..MAX_INBOUND_CONCURRENCY_PER_PEER {
        let tx = iter.next().expect("enough vector txs").transaction;
        downloads
            .as_mut()
            .download_if_needed_and_verify(Gossip::Tx(tx), Some(first), None)
            .unwrap_or_else(|e| panic!("queue tx {i} failed: {e:?}"));
    }

    // A further transaction from the SAME IP but a DIFFERENT port must be
    // rejected, because the cap is keyed on the host IP. Before the fix it
    // landed in a separate `SocketAddr` bucket and was accepted.
    let tx = iter.next().expect("enough vector txs").transaction;
    let same_ip_other_port: SocketAddr = "127.0.0.1:9999".parse().expect("valid socket addr");
    let result = downloads.as_mut().download_if_needed_and_verify(
        Gossip::Tx(tx),
        Some(same_ip_other_port),
        None,
    );
    assert!(
        matches!(result, Err(MempoolError::FullQueue)),
        "a transaction from the same IP on a different port must share the per-peer bucket, got {result:?}"
    );
}

/// Returns an enabled mempool with a mock transaction verifier, and the misbehavior receiver.
async fn enabled_mempool_with_mock_verifier(
    network: &Network,
    config: mempool::Config,
) -> (
    Mempool,
    MockTxVerifier,
    tokio::sync::mpsc::Receiver<zn::MisbehaviorReport>,
) {
    let peer_set: MockPeerSet = MockService::build().for_unit_tests();
    let (state, _read_only_state, latest_chain_tip, mut chain_tip_change) = zebra_state::init(
        StateConfig::ephemeral(),
        network,
        Height::MAX,
        ShieldedPoolFreezes::builtin(network),
        0,
    )
    .await;
    let mut state_service = ServiceBuilder::new().buffer(10).service(state);
    let tx_verifier: MockTxVerifier = MockService::build().for_unit_tests();
    let (sync_status, mut recent_syncs) = SyncStatus::new();
    let (misbehavior_tx, misbehavior_rx) = tokio::sync::mpsc::channel(10);
    let (mut mempool, mempool_changes, _transaction_verified) = Mempool::new(
        network,
        &config,
        Buffer::new(BoxService::new(peer_set), 1),
        state_service.clone(),
        Buffer::new(BoxService::new(tx_verifier.clone()), 1),
        sync_status,
        latest_chain_tip,
        chain_tip_change.clone(),
        misbehavior_tx,
    );
    mempool.skip_tip_age_check();
    let mut changes = mempool_changes.subscribe();
    tokio::spawn(async move { while changes.recv().await.is_ok() {} });

    let genesis: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES
        .zcash_deserialize_into()
        .unwrap();
    state_service
        .ready()
        .await
        .unwrap()
        .call(zebra_state::Request::CommitCheckpointVerifiedBlock(
            genesis.into(),
        ))
        .await
        .unwrap();
    chain_tip_change.wait_for_tip_change().await.unwrap();
    mempool.enable(&mut recent_syncs).await;

    (mempool, tx_verifier, misbehavior_rx)
}

/// Returns a Mainnet transaction with its outputs replaced by `outputs`.
fn transaction_with_outputs(
    network: &Network,
    outputs: Vec<transparent::Output>,
) -> zebra_chain::transaction::UnminedTx {
    let mut transaction = network
        .unmined_transactions_in_blocks(1..=10)
        .next()
        .expect("missing transaction")
        .transaction
        .transaction;
    Arc::make_mut(&mut transaction).set_outputs(outputs);
    transaction.into()
}

/// A peer's transaction with a dust output is rejected before verification, without scoring the
/// peer, like zcashd's `IsStandardTx()` check.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_rejects_non_standard_outputs_before_verification() -> Result<(), Report> {
    let _init_guard = zebra_test::init();
    let network = Network::Mainnet;
    let config = mempool::Config {
        tx_cost_limit: u64::MAX,
        ..Default::default()
    };
    let (mut mempool, mut tx_verifier, mut misbehavior_rx) =
        enabled_mempool_with_mock_verifier(&network, config).await;

    let dust_tx = transaction_with_outputs(
        &network,
        vec![transparent::Output {
            value: Amount::new(10),
            lock_script: p2pkh_script([0u8; 20]),
        }],
    );
    let dust_id = dust_tx.id;

    let source: std::net::SocketAddr = "203.0.113.7:8233".parse().unwrap();
    mempool
        .ready()
        .await
        .unwrap()
        .call(Request::QueueFromPeer {
            candidates: vec![Gossip::Tx(dust_tx)],
            source,
        })
        .await
        .expect("transaction is queued");

    let rejected = futures::future::poll_fn(|cx| {
        let _ = mempool.poll_ready(cx);
        match mempool.storage().rejection_error(&dust_id) {
            Some(error) => std::task::Poll::Ready(error),
            None => std::task::Poll::Pending,
        }
    });
    let error = timeout(Duration::from_secs(10), rejected)
        .await
        .expect("dust transaction is rejected");

    assert_eq!(
        error,
        MempoolError::StorageExactTip(ExactTipRejectionError::FailedStandard(
            storage::NonStandardTransactionError::IsDust
        )),
    );
    tx_verifier.expect_no_requests().await;
    assert!(
        misbehavior_rx.try_recv().is_err(),
        "a non-standard transaction doesn't score the peer"
    );

    Ok(())
}

/// The early output check uses the configured `max_datacarrier_bytes`, not the default.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_early_output_check_uses_configured_datacarrier_limit() -> Result<(), Report> {
    let _init_guard = zebra_test::init();
    let network = Network::Mainnet;
    let config = mempool::Config {
        tx_cost_limit: u64::MAX,
        max_datacarrier_bytes: Some(200),
        ..Default::default()
    };
    let (mut mempool, mut tx_verifier, _misbehavior_rx) =
        enabled_mempool_with_mock_verifier(&network, config).await;

    // A 103-byte OP_RETURN script: above the 83-byte default, below the configured 200.
    let mut op_return = vec![0x6a, 0x4c, 100];
    op_return.extend([0u8; 100]);
    let tx = transaction_with_outputs(
        &network,
        vec![transparent::Output {
            value: Amount::zero(),
            lock_script: transparent::Script::new(&op_return),
        }],
    );

    let source: std::net::SocketAddr = "203.0.113.7:8233".parse().unwrap();
    mempool
        .ready()
        .await
        .unwrap()
        .call(Request::QueueFromPeer {
            candidates: vec![Gossip::Tx(tx)],
            source,
        })
        .await
        .expect("transaction is queued");

    let verifier_request = tx_verifier.expect_request_that(|_| true);
    let drive = async {
        loop {
            let _ = futures::poll!(futures::future::poll_fn(|cx| mempool.poll_ready(cx)));
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        request = verifier_request => request.respond(Err(TransactionError::NoInputs)),
        _ = drive => unreachable!("the drive loop never ends"),
    }

    Ok(())
}

/// A transaction with a part in a pool listed in `reject_shielded_pools` is refused before
/// verification, and it reaches the verifier when another pool is listed instead. The refusal
/// stays cached after the next block, unlike other rejections, and doesn't change the score of
/// the peer that sent it.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_refuses_listed_shielded_pools() {
    use mempool::config::ShieldedPool::{Ironwood, Orchard, Sapling};
    use proptest::{prelude::*, strategy::ValueTree, test_runner::TestRunner};
    use std::task::Poll;

    let _init_guard = zebra_test::init();
    let mainnet_tx = |is_wanted: fn(&Transaction) -> bool| {
        Network::Mainnet
            .unmined_transactions_in_blocks(1..)
            .map(|tx| tx.transaction)
            .find(|tx| is_wanted(&tx.transaction))
            .expect("the Mainnet test blocks have coinbase, Sapling and Orchard transactions")
    };
    // The Mainnet test blocks are older than Ironwood, so generate a transaction. It spends a
    // transparent coinbase output, which Mainnet only allows into a shielded pool.
    let coinbase_spend = transparent::Input::PrevOut {
        outpoint: OutPoint::from_usize(mainnet_tx(Transaction::is_coinbase).id.mined_id(), 0),
        unlock_script: transparent::Script::new(&[]),
        sequence: u32::MAX,
    };
    let ironwood_tx = Transaction::v6_strategy(zebra_chain::LedgerState::default())
        .prop_filter("the transaction has Ironwood and no Sapling data", |tx| {
            tx.has_ironwood_shielded_data() && !tx.has_sapling_shielded_data()
        })
        .new_tree(&mut TestRunner::deterministic())
        .expect("the V6 strategy generates Ironwood transactions")
        .current()
        .with_transparent_inputs(vec![coinbase_spend])
        .with_transparent_outputs(Vec::new());

    let sapling_tx = mainnet_tx(|tx| !tx.is_coinbase() && tx.has_sapling_shielded_data());
    let orchard_tx = mainnet_tx(|tx| !tx.is_coinbase() && tx.has_orchard_shielded_data());

    for (pool, other_pool, tx) in [
        (Sapling, Ironwood, sapling_tx),
        (Orchard, Ironwood, orchard_tx),
        (Ironwood, Sapling, Arc::new(ironwood_tx).into()),
    ] {
        for listed in [pool, other_pool] {
            let config = mempool::Config {
                reject_shielded_pools: vec![listed],
                ..Default::default()
            };
            let (mut mempool, mut tx_verifier, mut misbehavior_rx) =
                enabled_mempool_with_mock_verifier(&Network::Mainnet, config).await;
            let candidates = vec![Gossip::Tx(tx.clone())];
            let source = "203.0.113.7:8233".parse().unwrap();
            let request = Request::QueueFromPeer { candidates, source };
            (&mut mempool).oneshot(request).await.unwrap();
            let refusal = futures::future::poll_fn(|cx| {
                let _ = mempool.poll_ready(cx);
                let refusal = mempool.storage().rejection_error(&tx.id);
                refusal.map_or(Poll::Pending, Poll::Ready)
            });

            // The verifier is called first, unless the transaction is refused before it.
            tokio::select! {
                request = tx_verifier.expect_request_that(|_| true) => {
                    assert_eq!(listed, other_pool, "a {pool:?} transaction is refused");
                    request.respond(Err(TransactionError::NoInputs));
                }
                error = refusal => {
                    let error = error.to_string();
                    assert_eq!(listed, pool, "a {pool:?} transaction is verified: {error}");
                    let named = format!("the {pool} pool, which mempool.reject_shielded_pools");
                    assert!(error.contains(&named), "{error}");
                    assert!(error.contains("until this node restarts"), "{error}");
                    assert!(misbehavior_rx.try_recv().is_err(), "a refusal scores no peer");
                }
            }

            // Both kinds of rejection are cached. A new block clears the rejections of the
            // verifier, and keeps the refusals.
            futures::future::poll_fn(|cx| {
                let _ = mempool.poll_ready(cx);
                match mempool.storage().contains_rejected(&tx.id) {
                    true => Poll::Ready(()),
                    false => Poll::Pending,
                }
            })
            .await;
            mempool.storage().clear_tip_rejections();
            assert_eq!(mempool.storage().contains_rejected(&tx.id), listed == pool);
        }
    }
}

/// A transaction queued the way `sendrawtransaction` queues it is refused for its pool, and the
/// caller gets an error that names the pool and the setting. With every other pool listed it
/// reaches the verifier.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_queue_request_refuses_listed_shielded_pools() {
    use mempool::config::ShieldedPool::{Ironwood, Orchard, Sapling};

    let _init_guard = zebra_test::init();
    let sapling_tx = Network::Mainnet
        .unmined_transactions_in_blocks(1..)
        .map(|tx| tx.transaction)
        .find(|tx| {
            let tx = &tx.transaction;
            !tx.is_coinbase() && tx.has_sapling_shielded_data() && !tx.has_orchard_shielded_data()
        })
        .expect("the Mainnet test blocks have Sapling transactions");

    for (pools, is_refused) in [(vec![Sapling], true), (vec![Orchard, Ironwood], false)] {
        let config = mempool::Config {
            reject_shielded_pools: pools.clone(),
            ..Default::default()
        };
        let (mut mempool, mut tx_verifier, _misbehavior_rx) =
            enabled_mempool_with_mock_verifier(&Network::Mainnet, config).await;

        let request = Request::Queue(vec![Gossip::Tx(sapling_tx.clone())]);
        let response = (&mut mempool).oneshot(request).await.unwrap();
        let Response::Queued(mut results) = response else {
            panic!("wrong response from mempool to Queue request");
        };
        let mut result_rx = results.remove(0).expect("the transaction is queued");
        let result = futures::future::poll_fn(|cx| {
            let _ = mempool.poll_ready(cx);
            result_rx.poll_unpin(cx)
        });

        // The verifier is called first, unless the transaction is refused before it.
        tokio::select! {
            request = tx_verifier.expect_request_that(|_| true) => {
                assert!(!is_refused, "a Sapling transaction is verified with {pools:?} listed");
                request.respond(Err(TransactionError::NoInputs));
            }
            result = result => {
                assert!(is_refused, "a Sapling transaction is refused with {pools:?} listed");
                let error = result
                    .expect("the result channel stays open")
                    .expect_err("the transaction is refused")
                    .to_string();
                let named = "the sapling pool, which mempool.reject_shielded_pools";
                assert!(error.contains(named), "{error}");
            }
        }
    }
}

/// Queue checks reap abandoned output channels without waiting for a new block.
#[tokio::test]
async fn stalled_tip_queue_check_prunes_abandoned_output_waiters() {
    let network = Network::Mainnet;
    let (mut mempool, _peers, _state, _tip_changes, _verifier, mut recent_syncs, _changes) =
        timeout(Duration::from_secs(30), setup(&network, u64::MAX, true))
            .await
            .expect("the ephemeral state initializes within the test deadline");
    mempool.enable(&mut recent_syncs).await;

    let live_outpoint = OutPoint::from_usize(zebra_chain::transaction::Hash([0x31; 32]), 0);
    let live_waiter = mempool
        .ready()
        .await
        .expect("enabled mempool accepts output requests")
        .call(Request::AwaitOutput(live_outpoint));

    for round in 0..2 {
        for index in 0..8 {
            let outpoint = OutPoint::from_usize(
                zebra_chain::transaction::Hash([0x32; 32]),
                round * 8 + index,
            );
            let abandoned = mempool
                .ready()
                .await
                .expect("enabled mempool accepts output requests")
                .call(Request::AwaitOutput(outpoint));
            drop(abandoned);
        }
        mempool.dummy_call().await;
        assert_eq!(
            mempool.storage().pending_outputs.len(),
            1,
            "queue checks retain only the live waiter while the chain tip remains fixed"
        );
    }

    let expected = transparent::CreatedOutput::Legacy(transparent::Output::new(
        Amount::zero(),
        transparent::Script::new(&[]),
    ));
    mempool
        .storage()
        .pending_outputs
        .respond(&live_outpoint, expected.clone());
    let response = timeout(Duration::from_secs(1), live_waiter)
        .await
        .expect("pruning must preserve the live receiver")
        .expect("live output request receives its matching output");
    assert!(matches!(response, Response::UnspentOutput(output) if output == expected));
    assert_eq!(mempool.storage().pending_outputs.len(), 0);
}

/// Builds a V7 transaction paying `fee` zatoshis from its transparent value pool.
fn balanced_v7_tx(
    inputs: Vec<transparent::Input>,
    outputs: Vec<transparent::Output>,
    pq_inputs: Vec<transparent::PqInput>,
    pq_outputs: Vec<transparent::PqOutput>,
    fee: u64,
) -> Transaction {
    use zcash_primitives::transaction::{
        zip248::{BundleId, BundleType, BundleVariant, ValuePoolDeltas},
        Authorized, TransactionData, TxVersion,
    };
    use zcash_protocol::value::ZatBalance;

    let unbalanced = Transaction::test_v7(
        inputs,
        outputs,
        pq_inputs,
        pq_outputs,
        zebra_chain::transaction::LockTime::unlocked(),
        Height(1_000),
    );
    let unbalanced: &TransactionData<Authorized> = &unbalanced;
    let fee = ZatBalance::from_u64(fee).unwrap();
    let deltas = ValuePoolDeltas::from_entries(
        [(BundleType::TRANSPARENT, fee), (BundleType::FEE, -fee)]
            .map(|(kind, value)| (BundleId::new(kind, BundleVariant::DEFAULT), value)),
    )
    .unwrap();
    let data = TransactionData::from_parts_with_value_pool_deltas(
        TxVersion::V7,
        unbalanced.consensus_branch_id(),
        unbalanced.lock_time(),
        unbalanced.expiry_height(),
        deltas,
        unbalanced.transparent_bundle().cloned(),
        None,
        None,
        None,
        None,
        None,
        Default::default(),
    )
    .unwrap();
    let mut bytes = Vec::new();
    data.freeze().unwrap().write(&mut bytes).unwrap();
    bytes.zcash_deserialize_into().unwrap()
}

/// Builds a signed, consensus-valid V7 PQ transaction whose serialized size is `target_size` bytes
/// (around 320,000 bytes), spending two PQ coins whose individual input scripts stay below the
/// 166,912-byte per-input standardness limit.
fn signed_v7_pq_tx_of_size(
    target_size: usize,
    seed_byte: u8,
) -> (
    zebra_chain::transaction::UnminedTx,
    HashMap<OutPoint, transparent::Utxo>,
) {
    use zcash_script::pq;
    use zebra_chain::{
        serialization::ZcashSerialize as _,
        transaction::{test_signing_pq::pq_unlock_script, PqSigningKey, SigHasher},
    };

    const OP_2DROP: u8 = 0x6d;
    const COIN_VALUE: u64 = 50_000_000;
    const FEE: u64 = 15_000_000;

    let key = PqSigningKey::from_seed(&[seed_byte; PqSigningKey::SEED_BYTES]);
    let mut body = vec![OP_2DROP; 10];
    body.extend(key.body());
    let lock = transparent::PqLock {
        format: transparent::PqFormat::ZERO,
        scheme: transparent::PqScheme::BONSAI,
        commitment: transparent::pq_commitment(&body),
    };
    let pq_coin = transparent::PqOutput::new(Amount::try_from(COIN_VALUE).unwrap(), lock);
    let outpoints = [
        OutPoint {
            hash: zebra_chain::transaction::Hash([seed_byte; 32]),
            index: 0,
        },
        OutPoint {
            hash: zebra_chain::transaction::Hash([seed_byte.wrapping_add(1); 32]),
            index: 1,
        },
    ];
    let utxos: HashMap<OutPoint, transparent::Utxo> = outpoints
        .into_iter()
        .map(|op| (op, transparent::Utxo::new_pq(pq_coin, Height(1), false)))
        .collect();

    let payment = transparent::Output::new(
        Amount::try_from(2 * COIN_VALUE - FEE).unwrap(),
        p2pkh_script([seed_byte; 20]),
    );
    let build_v7 = |scripts: [transparent::Script; 2]| -> Transaction {
        let pq_inputs = outpoints
            .into_iter()
            .zip(scripts)
            .map(|(outpoint, unlock_script)| transparent::PqInput {
                outpoint,
                sequence: u32::MAX,
                unlock_script,
            })
            .collect();
        balanced_v7_tx(
            Vec::new(),
            vec![payment.clone()],
            pq_inputs,
            Vec::new(),
            FEE,
        )
    };

    let unsigned = build_v7([transparent::Script::new(&[]), transparent::Script::new(&[])]);
    let sighasher = SigHasher::new(
        &unsigned,
        NetworkUpgrade::Nu8,
        Arc::new(Vec::new()),
        Arc::new(outpoints.into_iter().map(|op| (op, pq_coin)).collect()),
    )
    .unwrap();
    let sig0 = key.sign_pq_input(&sighasher, 0);
    let sig1 = key.sign_pq_input(&sighasher, 1);

    let make_script = |sig: &[u8], last_filler: usize| {
        assert!((256..=pq::MAX_ARGUMENT_BYTES).contains(&last_filler));
        let full_filler = vec![0x33; pq::MAX_ARGUMENT_BYTES];
        let tail_filler = vec![0x33; last_filler];
        let mut args: Vec<&[u8]> = Vec::with_capacity(21);
        args.push(sig);
        args.extend(std::iter::repeat_n(full_filler.as_slice(), 19));
        args.push(tail_filler.as_slice());
        let script = pq_unlock_script(&args, &body);
        assert!(script.as_raw_bytes().len() <= tx::check::MAX_STANDARD_PQ_SCRIPTSIG_SIZE);
        script
    };

    let first_last_filler = 3_500;
    let probe_last_filler = 3_500;
    let probe = build_v7([
        make_script(&sig0, first_last_filler),
        make_script(&sig1, probe_last_filler),
    ]);
    let probe_size = probe.zcash_serialized_size();
    let second_last_filler = if target_size >= probe_size {
        probe_last_filler + (target_size - probe_size)
    } else {
        probe_last_filler - (probe_size - target_size)
    };
    let tx = build_v7([
        make_script(&sig0, first_last_filler),
        make_script(&sig1, second_last_filler),
    ]);
    let unmined: zebra_chain::transaction::UnminedTx = Arc::new(tx).into();
    assert_eq!(unmined.size, target_size);

    (unmined, utxos)
}

/// The mempool accepts a consensus-valid transaction of 320,000 bytes and rejects a 320,001-byte
/// transaction as non-standard before verification without penalizing the peer, while block
/// verification still accepts the 320,001-byte transaction.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_enforces_standard_transaction_size_limit() -> Result<(), Report> {
    let _init_guard = zebra_test::init();

    let nu8 = 10;
    let network =
        zebra_chain::parameters::test_networks::with_activations(ConfiguredActivationHeights {
            nu8: Some(nu8),
            ..Default::default()
        });

    let (at_limit, mut utxos) = signed_v7_pq_tx_of_size(320_000, 0x21);
    let (oversized, oversized_utxos) = signed_v7_pq_tx_of_size(320_001, 0x41);
    utxos.extend(oversized_utxos);

    let utxos = Arc::new(utxos);
    let state_fn = tower::service_fn(move |req: zs::Request| {
        let utxos = utxos.clone();
        async move {
            let rsp = match req {
                zs::Request::Transaction(_) => zs::Response::Transaction(None),
                zs::Request::Tip => {
                    zs::Response::Tip(Some((Height(nu8 - 1), block::Hash([9; 32]))))
                }
                zs::Request::AwaitUtxo(outpoint) => zs::Response::Utxo(utxos[&outpoint].clone()),
                zs::Request::UnspentBestChainUtxo(outpoint) => {
                    zs::Response::UnspentBestChainUtxo(utxos.get(&outpoint).cloned())
                }
                zs::Request::CheckBestChainTipNullifiersAndAnchors(_) => {
                    zs::Response::ValidBestChainTipNullifiersAndAnchors
                }
                other => unreachable!("unexpected state request: {other:?}"),
            };
            Ok::<_, zs::BoxError>(rsp)
        }
    });

    // Both 320,000-byte and 320,001-byte transactions remain consensus-valid in blocks.
    for candidate in [&at_limit, &oversized] {
        tx::BlockTxVerifier::new(&network, state_fn.clone())
            .oneshot(tx::BlockRequest {
                transaction: candidate.transaction.clone(),
                known_utxos: Arc::new(HashMap::new()),
                height: Height(nu8),
                time: chrono::DateTime::<chrono::Utc>::MAX_UTC,
                transaction_hash: candidate.id.mined_id(),
            })
            .await
            .expect("blocks accept valid transactions above the 320,000-byte mempool limit");
    }

    let (mut tips, latest_chain_tip, chain_tip_change) =
        zebra_state::ChainTipSender::new(None, &network);
    let peer_set: MockPeerSet = MockService::build().for_unit_tests();
    let (_mempool_setup_tx, mempool_setup_rx) =
        tokio::sync::oneshot::channel::<Buffer<BoxService<Request, Response, BoxError>, Request>>();
    let real_verifier = tx::MempoolTxVerifier::new(&network, state_fn.clone(), mempool_setup_rx);
    let (sync_status, mut recent_syncs) = SyncStatus::new();
    let (misbehavior_tx, mut misbehavior_rx) = tokio::sync::mpsc::channel(10);
    let (mut mempool, mempool_changes, _transaction_verified) = Mempool::new(
        &network,
        &mempool::Config::default(),
        Buffer::new(BoxService::new(peer_set), 1),
        Buffer::new(BoxService::new(state_fn), 10),
        Buffer::new(BoxService::new(real_verifier), 10),
        sync_status,
        latest_chain_tip,
        chain_tip_change,
        misbehavior_tx,
    );
    let mut changes = mempool_changes.subscribe();
    tokio::spawn(async move { while changes.recv().await.is_ok() {} });

    tips.set_best_non_finalized_tip(zebra_state::ChainTipBlock {
        hash: block::Hash([9; 32]),
        height: Height(nu8 - 1),
        time: chrono::Utc::now(),
        transactions: Vec::new(),
        transaction_hashes: Arc::from([]),
        previous_block_hash: block::Hash([8; 32]),
    });
    mempool.enable(&mut recent_syncs).await;

    let source: std::net::SocketAddr = "203.0.113.7:8233".parse().unwrap();
    mempool
        .ready()
        .await
        .unwrap()
        .call(Request::QueueFromPeer {
            candidates: vec![Gossip::Tx(at_limit.clone()), Gossip::Tx(oversized.clone())],
            source,
        })
        .await
        .expect("both transactions are queued");

    timeout(
        Duration::from_secs(30),
        futures::future::poll_fn(|cx| {
            let _ = mempool.poll_ready(cx);
            let at_limit_done = mempool
                .storage()
                .contains_transaction_exact(&at_limit.id.mined_id())
                || mempool.storage().contains_rejected(&at_limit.id);
            let oversized_done = mempool
                .storage()
                .contains_transaction_exact(&oversized.id.mined_id())
                || mempool.storage().contains_rejected(&oversized.id);
            if at_limit_done && oversized_done {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        }),
    )
    .await
    .expect("mempool finishes processing both transactions");

    assert!(
        mempool
            .storage()
            .contains_transaction_exact(&at_limit.id.mined_id()),
        "320,000-byte transaction is accepted into the mempool"
    );
    assert!(
        !mempool
            .storage()
            .contains_transaction_exact(&oversized.id.mined_id()),
        "320,001-byte transaction must not be accepted into the mempool"
    );
    assert_eq!(
        mempool.storage().rejection_error(&oversized.id),
        Some(MempoolError::StorageExactTip(
            ExactTipRejectionError::FailedVerification(
                TransactionError::NonStandardTransactionSize { size: 320_001 }
            )
        )),
        "320,001-byte transaction must be cached as rejected for exceeding the standard size limit"
    );
    assert!(
        misbehavior_rx.try_recv().is_err(),
        "rejecting a non-standard >320,000-byte transaction must not penalize the peer"
    );

    // Consensus-invalid transactions above 320,000 bytes (for example, no inputs) still fail
    // structural consensus validation first and penalize the sending peer.
    let invalid_oversized_tx = Transaction::test_v4(
        Vec::new(),
        vec![
            transparent::Output {
                value: Amount::new(10_000),
                lock_script: p2pkh_script([0x22; 20]),
            };
            9_500
        ],
        zebra_chain::transaction::LockTime::unlocked(),
        Height(1_000),
    );
    let invalid_oversized: zebra_chain::transaction::UnminedTx =
        Arc::new(invalid_oversized_tx).into();
    assert!(invalid_oversized.size > 320_000);
    let invalid_oversized_id = invalid_oversized.id;
    mempool
        .ready()
        .await
        .unwrap()
        .call(Request::QueueFromPeer {
            candidates: vec![Gossip::Tx(invalid_oversized)],
            source,
        })
        .await
        .expect("consensus-invalid oversized transaction is queued");
    let invalid_error = timeout(
        Duration::from_secs(10),
        futures::future::poll_fn(|cx| {
            let _ = mempool.poll_ready(cx);
            mempool
                .storage()
                .rejection_error(&invalid_oversized_id)
                .map_or(std::task::Poll::Pending, std::task::Poll::Ready)
        }),
    )
    .await
    .expect("consensus-invalid oversized transaction is rejected");
    assert_eq!(
        invalid_error,
        MempoolError::StorageExactTip(ExactTipRejectionError::FailedVerification(
            TransactionError::NoInputs
        )),
    );
    assert!(
        misbehavior_rx.try_recv().is_ok(),
        "consensus-invalid >320,000-byte transactions must still penalize the peer"
    );

    Ok(())
}

/// The mempool admits a PQ child spending an unmined mempool PQ output (tracking and removing
/// dependencies with its parent), and immediately rejects cross-kind spends of unmined mempool
/// outputs with score 100 instead of stalling until the output-lookup timeout.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_chains_unmined_pq_spends_and_rejects_cross_kind_unmined_spends(
) -> Result<(), Report> {
    use zebra_chain::transaction::{test_signing_pq::pq_unlock_script, PqSigningKey, SigHasher};

    let _init_guard = zebra_test::init();

    let nu8 = 10;
    let network =
        zebra_chain::parameters::test_networks::with_activations(ConfiguredActivationHeights {
            nu8: Some(nu8),
            ..Default::default()
        });

    let key = PqSigningKey::from_seed(&[0x55; PqSigningKey::SEED_BYTES]);
    let lock = key.lock();

    // Mined PQ coin funding the parent transaction.
    let chain_outpoint = OutPoint {
        hash: zebra_chain::transaction::Hash([0x77; 32]),
        index: 0,
    };
    let chain_pq_coin = transparent::PqOutput::new(Amount::try_from(100_000_000)?, lock);
    let chain_utxo = transparent::Utxo::new_pq(chain_pq_coin, Height(1), false);

    // Parent creates one standard P2PKH legacy output (index 0) and one PQ output (index 1).
    let parent_legacy_out =
        transparent::Output::new(Amount::try_from(30_000_000)?, p2pkh_script([0x11; 20]));
    let parent_pq_out = transparent::PqOutput::new(Amount::try_from(60_000_000)?, lock);
    let parent_fee = 10_000_000;
    let sign_single_pq = |spent_outpoint: OutPoint,
                          spent_coin: transparent::PqOutput,
                          outputs: Vec<transparent::Output>,
                          pq_outputs: Vec<transparent::PqOutput>,
                          fee: u64|
     -> zebra_chain::transaction::UnminedTx {
        let unsigned = balanced_v7_tx(
            Vec::new(),
            outputs.clone(),
            vec![transparent::PqInput {
                outpoint: spent_outpoint,
                sequence: u32::MAX,
                unlock_script: transparent::Script::new(&[]),
            }],
            pq_outputs.clone(),
            fee,
        );
        let sighasher = SigHasher::new(
            &unsigned,
            NetworkUpgrade::Nu8,
            Arc::new(Vec::new()),
            Arc::new(vec![(spent_outpoint, spent_coin)]),
        )
        .unwrap();
        let sig = key.sign_pq_input(&sighasher, 0);
        let signed = balanced_v7_tx(
            Vec::new(),
            outputs,
            vec![transparent::PqInput {
                outpoint: spent_outpoint,
                sequence: u32::MAX,
                unlock_script: pq_unlock_script(&[&sig], &key.body()),
            }],
            pq_outputs,
            fee,
        );
        Arc::new(signed).into()
    };

    let parent = sign_single_pq(
        chain_outpoint,
        chain_pq_coin,
        vec![parent_legacy_out],
        vec![parent_pq_out],
        parent_fee,
    );
    let parent_hash = parent.id.mined_id();
    let unmined_legacy_outpoint = OutPoint {
        hash: parent_hash,
        index: 0,
    };
    let unmined_pq_outpoint = OutPoint {
        hash: parent_hash,
        index: 1,
    };

    // Valid PQ child spending the unmined PQ output at index 1, creating 1 legacy + 1 PQ output.
    let child_fee = 10_000_000;
    let child_pq_out = transparent::PqOutput::new(Amount::try_from(25_000_000)?, key.lock());
    let pq_child = sign_single_pq(
        unmined_pq_outpoint,
        parent_pq_out,
        vec![transparent::Output::new(
            Amount::try_from(25_000_000)?,
            p2pkh_script([0x22; 20]),
        )],
        vec![child_pq_out],
        child_fee,
    );
    let child_hash = pq_child.id.mined_id();
    let child_pq_outpoint = OutPoint {
        hash: child_hash,
        index: 1,
    };

    // Out-of-order PQ grandchild spending `pq_child`'s unmined PQ output before `pq_child` arrives.
    let pq_grandchild = sign_single_pq(
        child_pq_outpoint,
        child_pq_out,
        vec![transparent::Output::new(
            Amount::try_from(15_000_000)?,
            p2pkh_script([0x25; 20]),
        )],
        Vec::new(),
        10_000_000,
    );

    // Cross-kind invalid transaction 1: legacy input spending the unmined PQ output at index 1.
    let legacy_spends_unmined_pq: zebra_chain::transaction::UnminedTx = Arc::new(balanced_v7_tx(
        vec![transparent::Input::PrevOut {
            outpoint: unmined_pq_outpoint,
            unlock_script: transparent::Script::new(&[0x01, 0x51]),
            sequence: u32::MAX,
        }],
        vec![transparent::Output::new(
            Amount::try_from(50_000_000)?,
            p2pkh_script([0x33; 20]),
        )],
        Vec::new(),
        Vec::new(),
        10_000_000,
    ))
    .into();

    // Cross-kind invalid transaction 2: PQ input spending the unmined legacy output at index 0.
    let pq_spends_unmined_legacy: zebra_chain::transaction::UnminedTx = Arc::new(balanced_v7_tx(
        Vec::new(),
        vec![transparent::Output::new(
            Amount::try_from(20_000_000)?,
            p2pkh_script([0x44; 20]),
        )],
        vec![transparent::PqInput {
            outpoint: unmined_legacy_outpoint,
            sequence: u32::MAX,
            unlock_script: transparent::Script::new(&[0x51]),
        }],
        Vec::new(),
        10_000_000,
    ))
    .into();

    let state_fn = tower::service_fn(move |req: zs::Request| {
        let chain_utxo = chain_utxo.clone();
        async move {
            let rsp = match req {
                zs::Request::Transaction(_) => zs::Response::Transaction(None),
                zs::Request::Tip => {
                    zs::Response::Tip(Some((Height(nu8 - 1), block::Hash([9; 32]))))
                }
                zs::Request::UnspentBestChainUtxo(outpoint) => zs::Response::UnspentBestChainUtxo(
                    (outpoint == chain_outpoint).then_some(chain_utxo),
                ),
                zs::Request::CheckBestChainTipNullifiersAndAnchors(_) => {
                    zs::Response::ValidBestChainTipNullifiersAndAnchors
                }
                other => unreachable!("unexpected state request: {other:?}"),
            };
            Ok::<_, zs::BoxError>(rsp)
        }
    });

    let (mut tips, latest_chain_tip, chain_tip_change) =
        zebra_state::ChainTipSender::new(None, &network);
    let peer_set: MockPeerSet = MockService::build().for_unit_tests();
    let (mempool_setup_tx, mempool_setup_rx) =
        tokio::sync::oneshot::channel::<Buffer<BoxService<Request, Response, BoxError>, Request>>();
    let real_verifier = tx::MempoolTxVerifier::new(&network, state_fn.clone(), mempool_setup_rx);
    let (sync_status, mut recent_syncs) = SyncStatus::new();
    let (misbehavior_tx, mut misbehavior_rx) = tokio::sync::mpsc::channel(10);
    let (mut mempool, mempool_changes, transaction_verified) = Mempool::new(
        &network,
        &mempool::Config::default(),
        Buffer::new(BoxService::new(peer_set), 1),
        Buffer::new(BoxService::new(state_fn), 10),
        Buffer::new(BoxService::new(real_verifier), 10),
        sync_status,
        latest_chain_tip,
        chain_tip_change,
        misbehavior_tx,
    );
    let mut changes = mempool_changes.subscribe();
    tokio::spawn(async move { while changes.recv().await.is_ok() {} });

    tips.set_best_non_finalized_tip(zebra_state::ChainTipBlock {
        hash: block::Hash([9; 32]),
        height: Height(nu8 - 1),
        time: chrono::Utc::now(),
        transactions: Vec::new(),
        transaction_hashes: Arc::from([]),
        previous_block_hash: block::Hash([8; 32]),
    });
    mempool.enable(&mut recent_syncs).await;

    let mempool_service = Buffer::new(BoxService::new(mempool), 10);
    let _ = mempool_setup_tx.send(mempool_service.clone());

    // Background queue checker task so AwaitOutput and verified downloads make progress promptly.
    let mut checker_mempool = mempool_service.clone();
    let checker_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = transaction_verified.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
            let Ok(svc) = checker_mempool.ready().await else {
                break;
            };
            let _ = svc.call(Request::CheckForVerifiedTransactions).await;
        }
    });

    // Submit parent and valid PQ child via Queue and await both verification receivers.
    let queue_one = |mut svc: Buffer<BoxService<Request, Response, BoxError>, Request>,
                     unmined: zebra_chain::transaction::UnminedTx| async move {
        let Response::Queued(mut results) = svc
            .ready()
            .await
            .unwrap()
            .call(Request::Queue(vec![Gossip::Tx(unmined)]))
            .await
            .unwrap()
        else {
            unreachable!("Queue responds with Queued");
        };
        results.pop().unwrap().unwrap().await.unwrap()
    };

    timeout(
        Duration::from_secs(10),
        queue_one(mempool_service.clone(), parent.clone()),
    )
    .await
    .expect("parent verification finishes")
    .expect("parent PQ transaction is admitted to the mempool");

    // Queue `pq_grandchild` BEFORE `pq_child` so its AwaitOutput parks in PendingOutputs until
    // `pq_child` is verified and inserted.
    let grandchild_task = tokio::spawn(queue_one(mempool_service.clone(), pq_grandchild.clone()));
    tokio::time::sleep(Duration::from_millis(50)).await;

    timeout(
        Duration::from_secs(10),
        queue_one(mempool_service.clone(), pq_child.clone()),
    )
    .await
    .expect("child verification finishes")
    .expect("PQ child spending unmined mempool PQ output must be admitted to the mempool");

    timeout(Duration::from_secs(10), grandchild_task)
        .await
        .expect("grandchild verification finishes after child arrives")
        .expect("grandchild task succeeds")
        .expect("out-of-order PQ grandchild spending unmined PQ output must be admitted");

    // Verify dependencies are tracked in FullTransactions.
    let mut query_svc = mempool_service.clone();
    let Response::FullTransactions {
        transactions,
        transaction_dependencies,
        ..
    } = query_svc
        .ready()
        .await
        .unwrap()
        .call(Request::FullTransactions)
        .await
        .unwrap()
    else {
        unreachable!("FullTransactions responds with FullTransactions");
    };
    assert_eq!(transactions.len(), 3);
    assert_eq!(
        transaction_dependencies.direct_dependencies(&child_hash),
        std::collections::HashSet::from([parent_hash]),
    );
    assert_eq!(
        transaction_dependencies.direct_dependencies(&pq_grandchild.id.mined_id()),
        std::collections::HashSet::from([child_hash]),
    );

    // Cross-kind spends of unmined outputs must fail immediately (< 5s, far below the 60s
    // AwaitOutput timeout) and penalize the sending peer with score 100.
    let source: std::net::SocketAddr = "203.0.113.9:8233".parse().unwrap();
    for bad_tx in [legacy_spends_unmined_pq, pq_spends_unmined_legacy] {
        let bad_id = bad_tx.id;
        let mut peer_svc = mempool_service.clone();
        peer_svc
            .ready()
            .await
            .unwrap()
            .call(Request::QueueFromPeer {
                candidates: vec![Gossip::Tx(bad_tx)],
                source,
            })
            .await
            .unwrap();
        let report = timeout(Duration::from_secs(5), misbehavior_rx.recv())
            .await
            .expect("cross-kind spend of unmined output must reject immediately without stalling")
            .expect("misbehavior channel open");
        assert_eq!(
            report.score, 100,
            "cross-kind spend {bad_id:?} must score 100"
        );
    }

    checker_handle.abort();
    Ok(())
}

/// Builds a signed, consensus-valid V7 PQ transaction of exact `target_size` bytes spending
/// two specified PQ coins into `pq_outputs` while paying `fee` zatoshis.
fn signed_v7_pq_spend_of_size(
    target_size: usize,
    key: &zebra_chain::transaction::PqSigningKey,
    body: &[u8],
    spent_coins: [(OutPoint, transparent::PqOutput); 2],
    pq_outputs: Vec<transparent::PqOutput>,
    fee: u64,
) -> zebra_chain::transaction::UnminedTx {
    use zcash_script::pq;
    use zebra_chain::{
        serialization::ZcashSerialize as _,
        transaction::{test_signing_pq::pq_unlock_script, SigHasher},
    };

    let build_v7 = |scripts: [transparent::Script; 2]| -> Transaction {
        let pq_inputs = spent_coins
            .iter()
            .zip(scripts)
            .map(|((outpoint, _), unlock_script)| transparent::PqInput {
                outpoint: *outpoint,
                sequence: u32::MAX,
                unlock_script,
            })
            .collect();
        balanced_v7_tx(Vec::new(), Vec::new(), pq_inputs, pq_outputs.clone(), fee)
    };

    let unsigned = build_v7([transparent::Script::new(&[]), transparent::Script::new(&[])]);
    let sighasher = SigHasher::new(
        &unsigned,
        NetworkUpgrade::Nu8,
        Arc::new(Vec::new()),
        Arc::new(spent_coins.to_vec()),
    )
    .unwrap();
    let sig0 = key.sign_pq_input(&sighasher, 0);
    let sig1 = key.sign_pq_input(&sighasher, 1);

    let make_script = |sig: &[u8], last_filler: usize| {
        assert!((256..=pq::MAX_ARGUMENT_BYTES).contains(&last_filler));
        let full_filler = vec![0x33; pq::MAX_ARGUMENT_BYTES];
        let tail_filler = vec![0x33; last_filler];
        let mut args: Vec<&[u8]> = Vec::with_capacity(21);
        args.push(sig);
        args.extend(std::iter::repeat_n(full_filler.as_slice(), 19));
        args.push(tail_filler.as_slice());
        let script = pq_unlock_script(&args, body);
        assert!(script.as_raw_bytes().len() <= tx::check::MAX_STANDARD_PQ_SCRIPTSIG_SIZE);
        script
    };

    let first_last_filler = 3_500;
    let probe_last_filler = 3_500;
    let probe = build_v7([
        make_script(&sig0, first_last_filler),
        make_script(&sig1, probe_last_filler),
    ]);
    let probe_size = probe.zcash_serialized_size();
    let second_last_filler = if target_size >= probe_size {
        probe_last_filler + (target_size - probe_size)
    } else {
        probe_last_filler - (probe_size - target_size)
    };
    let signed = build_v7([
        make_script(&sig0, first_last_filler),
        make_script(&sig1, second_last_filler),
    ]);
    let unmined: zebra_chain::transaction::UnminedTx = Arc::new(signed).into();
    assert_eq!(unmined.size, target_size);
    unmined
}

/// Regression test for 0-conf post-quantum transitive eviction under `tx_cost_limit` pressure:
/// - when inserting a 320,000-byte V7 0-conf PQ child `C` evicts its 320,000-byte unmined PQ
///   parent `P`, `Mempool` returns `Err(MissingOutput)` to `C`'s caller, never announces `C` as
///   `Added`/gossiped, emits `Invalidated` for evicted `P`, fails `AwaitOutput` fast on `P`
///   without stalling 60s or scoring peers, and admits `C` once `P` is mined in the next block;
/// - when both `P` and `C` were previously admitted and an independent 320,000-byte PQ transaction
///   `D` evicts `P`, `Mempool` emits `Added({D})` and `Invalidated({P, C})` containing only the
///   previously admitted evicted transactions.
#[tokio::test(flavor = "multi_thread")]
async fn mempool_pq_transitive_eviction_propagates_invalidations_and_readmits_child_after_parent_mined(
) -> Result<(), Report> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use zebra_chain::transaction::{test_signing_pq::pq_unlock_script, PqSigningKey, SigHasher};

    let _init_guard = zebra_test::init();

    let nu8 = 10;
    let network =
        zebra_chain::parameters::test_networks::with_activations(ConfiguredActivationHeights {
            nu8: Some(nu8),
            ..Default::default()
        });

    const OP_2DROP: u8 = 0x6d;
    let key = PqSigningKey::from_seed(&[0x61; PqSigningKey::SEED_BYTES]);
    let mut body = vec![OP_2DROP; 10];
    body.extend(key.body());
    let lock = transparent::PqLock {
        format: transparent::PqFormat::ZERO,
        scheme: transparent::PqScheme::BONSAI,
        commitment: transparent::pq_commitment(&body),
    };

    let root_coin = transparent::PqOutput::new(Amount::try_from(50_000_000)?, lock);
    let root_outpoints = [
        OutPoint {
            hash: zebra_chain::transaction::Hash([0x71; 32]),
            index: 0,
        },
        OutPoint {
            hash: zebra_chain::transaction::Hash([0x72; 32]),
            index: 1,
        },
    ];

    let parent_pq_out = transparent::PqOutput::new(Amount::try_from(45_000_000)?, lock);
    let parent = signed_v7_pq_spend_of_size(
        tx::check::MAX_STANDARD_TX_SIZE,
        &key,
        &body,
        [
            (root_outpoints[0], root_coin),
            (root_outpoints[1], root_coin),
        ],
        vec![parent_pq_out, parent_pq_out],
        10_000_000,
    );
    let parent_hash = parent.id.mined_id();
    let parent_outpoints = [
        OutPoint {
            hash: parent_hash,
            index: 0,
        },
        OutPoint {
            hash: parent_hash,
            index: 1,
        },
    ];

    let child_pq_out = transparent::PqOutput::new(Amount::try_from(80_000_000)?, lock);
    let child = signed_v7_pq_spend_of_size(
        tx::check::MAX_STANDARD_TX_SIZE,
        &key,
        &body,
        [
            (parent_outpoints[0], parent_pq_out),
            (parent_outpoints[1], parent_pq_out),
        ],
        vec![child_pq_out],
        10_000_000,
    );

    // Compact PQ sibling spending `parent`'s output 0 to verify `AwaitOutput` fast-fail when
    // `parent` is already in `RandomlyEvicted`.
    let sibling = {
        let single_key = PqSigningKey::from_seed(&[0x62; PqSigningKey::SEED_BYTES]);
        let sibling_out =
            transparent::PqOutput::new(Amount::try_from(40_000_000)?, single_key.lock());
        let unsigned = balanced_v7_tx(
            Vec::new(),
            Vec::new(),
            vec![transparent::PqInput {
                outpoint: parent_outpoints[0],
                sequence: u32::MAX,
                unlock_script: transparent::Script::new(&[]),
            }],
            vec![sibling_out],
            5_000_000,
        );
        let sighasher = SigHasher::new(
            &unsigned,
            NetworkUpgrade::Nu8,
            Arc::new(Vec::new()),
            Arc::new(vec![(parent_outpoints[0], parent_pq_out)]),
        )
        .unwrap();
        let sig_for_parent_lock = key.sign_pq_input(&sighasher, 0);
        let mut args: Vec<&[u8]> = vec![&sig_for_parent_lock];
        args.extend(std::iter::repeat_n(&[1u8][..], 20));
        let signed = balanced_v7_tx(
            Vec::new(),
            Vec::new(),
            vec![transparent::PqInput {
                outpoint: parent_outpoints[0],
                sequence: u32::MAX,
                unlock_script: pq_unlock_script(&args, &body),
            }],
            vec![sibling_out],
            5_000_000,
        );
        let unmined: zebra_chain::transaction::UnminedTx = Arc::new(signed).into();
        unmined
    };

    let (unrelated, unrelated_utxos) =
        signed_v7_pq_tx_of_size(tx::check::MAX_STANDARD_TX_SIZE, 0x91);

    let queue_one = |mut svc: Buffer<BoxService<Request, Response, BoxError>, Request>,
                     unmined: zebra_chain::transaction::UnminedTx| async move {
        let Response::Queued(mut results) = svc
            .ready()
            .await
            .unwrap()
            .call(Request::Queue(vec![Gossip::Tx(unmined)]))
            .await
            .unwrap()
        else {
            unreachable!("Queue responds with Queued");
        };
        results.pop().unwrap().unwrap().await.unwrap()
    };

    // Part 1: `tx_cost_limit = 320_000`. `parent` is admitted; inserting 0-conf `child` evicts `parent`.
    let mut verified_parent_eviction_flow = false;
    for _ in 0..64 {
        let parent_mined = Arc::new(AtomicBool::new(false));
        let tip_height_state = Arc::new(std::sync::Mutex::new((
            Height(nu8 - 1),
            block::Hash([9; 32]),
        )));
        let base_utxos: Arc<HashMap<OutPoint, transparent::Utxo>> = Arc::new(
            root_outpoints
                .into_iter()
                .map(|op| (op, transparent::Utxo::new_pq(root_coin, Height(1), false)))
                .collect(),
        );
        let parent_mined_for_state = parent_mined.clone();
        let tip_for_state = tip_height_state.clone();
        let parent_tx_for_state = parent.transaction.clone();
        let state_fn = tower::service_fn(move |req: zs::Request| {
            let base_utxos = base_utxos.clone();
            let parent_tx = parent_tx_for_state.clone();
            let is_parent_mined = parent_mined_for_state.load(Ordering::SeqCst);
            let (cur_height, cur_hash) = *tip_for_state.lock().unwrap();
            async move {
                let rsp = match req {
                    zs::Request::Transaction(hash) => zs::Response::Transaction(
                        (is_parent_mined && hash == parent_hash).then_some(parent_tx),
                    ),
                    zs::Request::Tip => zs::Response::Tip(Some((cur_height, cur_hash))),
                    zs::Request::UnspentBestChainUtxo(outpoint) => {
                        let utxo = if is_parent_mined {
                            (outpoint == parent_outpoints[0] || outpoint == parent_outpoints[1])
                                .then(|| {
                                    transparent::Utxo::new_pq(parent_pq_out, Height(nu8 + 1), false)
                                })
                        } else {
                            base_utxos.get(&outpoint).cloned()
                        };
                        zs::Response::UnspentBestChainUtxo(utxo)
                    }
                    zs::Request::CheckBestChainTipNullifiersAndAnchors(_) => {
                        zs::Response::ValidBestChainTipNullifiersAndAnchors
                    }
                    other => unreachable!("unexpected state request: {other:?}"),
                };
                Ok::<_, zs::BoxError>(rsp)
            }
        });

        let (mut tips, latest_chain_tip, chain_tip_change) =
            zebra_state::ChainTipSender::new(None, &network);
        let peer_set: MockPeerSet = MockService::build().for_unit_tests();
        let (mempool_setup_tx, mempool_setup_rx) = tokio::sync::oneshot::channel::<
            Buffer<BoxService<Request, Response, BoxError>, Request>,
        >();
        let real_verifier =
            tx::MempoolTxVerifier::new(&network, state_fn.clone(), mempool_setup_rx);
        let (sync_status, mut recent_syncs) = SyncStatus::new();
        let (misbehavior_tx, mut misbehavior_rx) = tokio::sync::mpsc::channel(10);
        let (mut mempool, mempool_changes, transaction_verified) = Mempool::new(
            &network,
            &mempool::Config {
                tx_cost_limit: 320_000,
                ..Default::default()
            },
            Buffer::new(BoxService::new(peer_set), 1),
            Buffer::new(BoxService::new(state_fn), 10),
            Buffer::new(BoxService::new(real_verifier), 10),
            sync_status,
            latest_chain_tip,
            chain_tip_change,
            misbehavior_tx,
        );
        let mut changes = mempool_changes.subscribe();

        tips.set_best_non_finalized_tip(zebra_state::ChainTipBlock {
            hash: block::Hash([9; 32]),
            height: Height(nu8 - 1),
            time: chrono::Utc::now(),
            transactions: Vec::new(),
            transaction_hashes: Arc::from([]),
            previous_block_hash: block::Hash([8; 32]),
        });
        mempool.enable(&mut recent_syncs).await;

        let mempool_service = Buffer::new(BoxService::new(mempool), 10);
        let _ = mempool_setup_tx.send(mempool_service.clone());

        let mut checker_mempool = mempool_service.clone();
        let checker_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = transaction_verified.notified() => {}
                    _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                }
                let Ok(svc) = checker_mempool.ready().await else {
                    break;
                };
                let _ = svc.call(Request::CheckForVerifiedTransactions).await;
            }
        });

        timeout(
            Duration::from_secs(10),
            queue_one(mempool_service.clone(), parent.clone()),
        )
        .await
        .expect("parent verification finishes")
        .expect("320,000-byte parent PQ transaction fits in tx_cost_limit");

        let added_parent = timeout(Duration::from_secs(3), changes.recv())
            .await
            .expect("parent Added notification arrives")
            .expect("change channel open");
        assert_eq!(
            added_parent,
            MempoolChange::added(HashSet::from([parent.id]))
        );

        let child_result = timeout(
            Duration::from_secs(10),
            queue_one(mempool_service.clone(), child.clone()),
        )
        .await
        .expect("child verification finishes");

        let child_err = child_result
            .expect_err("inserting 320 KB child over 320 KB cost limit must return Err")
            .downcast::<MempoolError>()
            .expect("queue error downcasts to MempoolError");

        if *child_err
            == MempoolError::StorageEffectsChain(SameEffectsChainRejectionError::RandomlyEvicted)
        {
            // `child` itself was randomly picked; verify `child` was not broadcast as `Added`,
            // then retry until `parent` is the chosen victim.
            let change = timeout(Duration::from_secs(3), changes.recv())
                .await
                .expect("Invalidated notification arrives")
                .expect("change channel open");
            assert_eq!(
                change,
                MempoolChange::invalidated(HashSet::from([child.id]))
            );
            checker_handle.abort();
            continue;
        }

        assert_eq!(
            *child_err,
            MempoolError::StorageEffectsTip(SameEffectsTipRejectionError::MissingOutput),
            "transitively evicted 0-conf PQ child must fail with tip-scoped MissingOutput"
        );

        // `child` must NOT be broadcast as `Added` / gossiped, and `parent` must be reported in `Invalidated`.
        let mut invalidated_seen = HashSet::new();
        while let Ok(change) = changes.try_recv() {
            assert!(
                !change.is_added(),
                "evicted 0-conf PQ child must never be broadcast as Added: {change:?}"
            );
            if change.kind() == zebra_node_services::mempool::MempoolChangeKind::Invalidated {
                invalidated_seen.extend(change.into_tx_ids());
            }
        }
        if invalidated_seen.is_empty() {
            let change = timeout(Duration::from_secs(3), changes.recv())
                .await
                .expect("Invalidated notification arrives")
                .expect("change channel open");
            assert!(!change.is_added());
            invalidated_seen.extend(change.into_tx_ids());
        }
        assert!(
            invalidated_seen.contains(&parent.id),
            "previously admitted evicted parent must be broadcast in Invalidated: {invalidated_seen:?}"
        );

        // Neither `parent` nor `child` remains in the mempool.
        let Response::TransactionIds(ids) = mempool_service
            .clone()
            .oneshot(Request::TransactionIds)
            .await
            .unwrap()
        else {
            unreachable!();
        };
        assert!(ids.is_empty());

        // `Request::AwaitOutput` for an output of `RandomlyEvicted` `parent` must fail fast
        // immediately instead of stalling for 60s.
        let await_err = timeout(
            Duration::from_secs(2),
            mempool_service
                .clone()
                .oneshot(Request::AwaitOutput(parent_outpoints[0])),
        )
        .await
        .expect("AwaitOutput on RandomlyEvicted parent must fail fast without stalling")
        .expect_err("AwaitOutput on RandomlyEvicted parent must return Err");
        assert_eq!(
            *await_err
                .downcast::<TransactionError>()
                .expect("AwaitOutput error downcasts to TransactionError"),
            TransactionError::TransparentInputNotFound,
        );

        // Advance the tip by an empty block (height `nu8`, `parent` NOT yet mined) and submit
        // `sibling` from a peer: `AwaitOutput` still fails fast (< 5s, vs 60s timeout) with
        // zero peer misbehavior penalty.
        *tip_height_state.lock().unwrap() = (Height(nu8), block::Hash([10; 32]));
        tips.set_best_non_finalized_tip(zebra_state::ChainTipBlock {
            hash: block::Hash([10; 32]),
            height: Height(nu8),
            time: chrono::Utc::now(),
            transactions: Vec::new(),
            transaction_hashes: Arc::from([]),
            previous_block_hash: block::Hash([9; 32]),
        });
        mempool_service
            .clone()
            .oneshot(Request::CheckForVerifiedTransactions)
            .await
            .unwrap();

        let source: std::net::SocketAddr = "203.0.113.42:8233".parse().unwrap();
        mempool_service
            .clone()
            .oneshot(Request::QueueFromPeer {
                candidates: vec![Gossip::Tx(sibling.clone())],
                source,
            })
            .await
            .unwrap();
        timeout(Duration::from_secs(5), async {
            loop {
                let Response::RejectedTransactionIds(rejected) = mempool_service
                    .clone()
                    .oneshot(Request::RejectedTransactionIds(HashSet::from([sibling.id])))
                    .await
                    .unwrap()
                else {
                    unreachable!();
                };
                if rejected.contains(&sibling.id) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("sibling spending RandomlyEvicted parent must fail fast without 60s stall");
        assert!(
            misbehavior_rx.try_recv().is_err(),
            "fast-failed AwaitOutput on locally evicted parent must not penalize the peer"
        );

        // Now mine `parent` in the next block (height `nu8 + 1`). Because `child`'s transitive
        // eviction rejection was tip-scoped (not 60-minute `RecentlyEvicted`), `child` can now
        // be admitted immediately!
        while changes.try_recv().is_ok() {}
        parent_mined.store(true, Ordering::SeqCst);
        *tip_height_state.lock().unwrap() = (Height(nu8 + 1), block::Hash([11; 32]));
        tips.set_best_non_finalized_tip(zebra_state::ChainTipBlock {
            hash: block::Hash([11; 32]),
            height: Height(nu8 + 1),
            time: chrono::Utc::now(),
            transactions: vec![parent.transaction.clone()],
            transaction_hashes: Arc::from([parent_hash]),
            previous_block_hash: block::Hash([10; 32]),
        });
        mempool_service
            .clone()
            .oneshot(Request::CheckForVerifiedTransactions)
            .await
            .unwrap();

        timeout(
            Duration::from_secs(10),
            queue_one(mempool_service.clone(), child.clone()),
        )
        .await
        .expect("child verification after parent is mined finishes")
        .expect("child must be admitted once its evicted parent is mined");

        let added_child = timeout(Duration::from_secs(3), async {
            loop {
                let change = changes.recv().await.expect("change channel open");
                if change.is_added() {
                    break change;
                }
            }
        })
        .await
        .expect("child Added notification arrives");
        assert_eq!(added_child, MempoolChange::added(HashSet::from([child.id])));

        let Response::TransactionIds(ids) = mempool_service
            .clone()
            .oneshot(Request::TransactionIds)
            .await
            .unwrap()
        else {
            unreachable!();
        };
        assert_eq!(ids, HashSet::from([child.id]));

        checker_handle.abort();
        verified_parent_eviction_flow = true;
        break;
    }
    assert!(
        verified_parent_eviction_flow,
        "expected parent eviction draw within 64 trials"
    );

    // Part 2: `tx_cost_limit = 640_000`. Both `parent` and `child` are admitted first, then an
    // independent 320,000-byte transaction `unrelated` evicts `parent` (and transitively `child`),
    // emitting `Added({unrelated})` and `Invalidated({parent, child})` (only previously admitted
    // evicted transactions).
    let mut all_utxos: HashMap<OutPoint, transparent::Utxo> = root_outpoints
        .into_iter()
        .map(|op| (op, transparent::Utxo::new_pq(root_coin, Height(1), false)))
        .collect();
    all_utxos.extend(unrelated_utxos);
    let all_utxos = Arc::new(all_utxos);

    let mut verified_unrelated_evicts_chain = false;
    for _ in 0..64 {
        let all_utxos_for_state = all_utxos.clone();
        let state_fn = tower::service_fn(move |req: zs::Request| {
            let utxos = all_utxos_for_state.clone();
            async move {
                let rsp = match req {
                    zs::Request::Transaction(_) => zs::Response::Transaction(None),
                    zs::Request::Tip => {
                        zs::Response::Tip(Some((Height(nu8 - 1), block::Hash([9; 32]))))
                    }
                    zs::Request::UnspentBestChainUtxo(outpoint) => {
                        zs::Response::UnspentBestChainUtxo(utxos.get(&outpoint).cloned())
                    }
                    zs::Request::CheckBestChainTipNullifiersAndAnchors(_) => {
                        zs::Response::ValidBestChainTipNullifiersAndAnchors
                    }
                    other => unreachable!("unexpected state request: {other:?}"),
                };
                Ok::<_, zs::BoxError>(rsp)
            }
        });

        let (mut tips, latest_chain_tip, chain_tip_change) =
            zebra_state::ChainTipSender::new(None, &network);
        let peer_set: MockPeerSet = MockService::build().for_unit_tests();
        let (mempool_setup_tx, mempool_setup_rx) = tokio::sync::oneshot::channel::<
            Buffer<BoxService<Request, Response, BoxError>, Request>,
        >();
        let real_verifier =
            tx::MempoolTxVerifier::new(&network, state_fn.clone(), mempool_setup_rx);
        let (sync_status, mut recent_syncs) = SyncStatus::new();
        let (misbehavior_tx, _misbehavior_rx) = tokio::sync::mpsc::channel(10);
        let (mut mempool, mempool_changes, transaction_verified) = Mempool::new(
            &network,
            &mempool::Config {
                tx_cost_limit: 640_000,
                ..Default::default()
            },
            Buffer::new(BoxService::new(peer_set), 1),
            Buffer::new(BoxService::new(state_fn), 10),
            Buffer::new(BoxService::new(real_verifier), 10),
            sync_status,
            latest_chain_tip,
            chain_tip_change,
            misbehavior_tx,
        );
        let mut changes = mempool_changes.subscribe();

        tips.set_best_non_finalized_tip(zebra_state::ChainTipBlock {
            hash: block::Hash([9; 32]),
            height: Height(nu8 - 1),
            time: chrono::Utc::now(),
            transactions: Vec::new(),
            transaction_hashes: Arc::from([]),
            previous_block_hash: block::Hash([8; 32]),
        });
        mempool.enable(&mut recent_syncs).await;

        let mempool_service = Buffer::new(BoxService::new(mempool), 10);
        let _ = mempool_setup_tx.send(mempool_service.clone());

        let mut checker_mempool = mempool_service.clone();
        let checker_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = transaction_verified.notified() => {}
                    _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                }
                let Ok(svc) = checker_mempool.ready().await else {
                    break;
                };
                let _ = svc.call(Request::CheckForVerifiedTransactions).await;
            }
        });

        queue_one(mempool_service.clone(), parent.clone())
            .await
            .expect("parent admitted");
        assert_eq!(
            timeout(Duration::from_secs(3), changes.recv())
                .await
                .unwrap()
                .unwrap(),
            MempoolChange::added(HashSet::from([parent.id]))
        );

        queue_one(mempool_service.clone(), child.clone())
            .await
            .expect("0-conf child admitted");
        assert_eq!(
            timeout(Duration::from_secs(3), changes.recv())
                .await
                .unwrap()
                .unwrap(),
            MempoolChange::added(HashSet::from([child.id]))
        );

        let unrelated_res = queue_one(mempool_service.clone(), unrelated.clone()).await;
        let Response::TransactionIds(remaining_ids) = mempool_service
            .clone()
            .oneshot(Request::TransactionIds)
            .await
            .unwrap()
        else {
            unreachable!();
        };

        if unrelated_res.is_ok() && remaining_ids == HashSet::from([unrelated.id]) {
            let mut seen_added = HashSet::new();
            let mut seen_invalidated = HashSet::new();
            for _ in 0..2 {
                let change = timeout(Duration::from_secs(3), changes.recv())
                    .await
                    .expect("Added and Invalidated notifications arrive")
                    .expect("change channel open");
                match change.kind() {
                    zebra_node_services::mempool::MempoolChangeKind::Added => {
                        seen_added.extend(change.into_tx_ids());
                    }
                    zebra_node_services::mempool::MempoolChangeKind::Invalidated => {
                        seen_invalidated.extend(change.into_tx_ids());
                    }
                    other => panic!("unexpected MempoolChangeKind: {other:?}"),
                }
            }
            assert_eq!(seen_added, HashSet::from([unrelated.id]));
            assert_eq!(
                seen_invalidated,
                HashSet::from([parent.id, child.id]),
                "Invalidated must report only previously admitted evicted transactions"
            );
            checker_handle.abort();
            verified_unrelated_evicts_chain = true;
            break;
        }

        checker_handle.abort();
    }
    assert!(
        verified_unrelated_evicts_chain,
        "expected parent draw to transitively evict both previously admitted residents within 64 trials"
    );

    Ok(())
}

/// Regression test for mining a parent transaction while a valid child is mid-verification:
/// 1. Child `C` misses parent `P` in `StateService` before `P` is mined and enters `AwaitOutput(P)`.
/// 2. Sibling `S` also misses `P` in `StateService` right before `TipAction::Grow` mines `P`, and
///    issues `AwaitOutput(P)` right after `TipAction::Grow` marks `P` as `Mined`.
/// 3. Both in-flight verifications resolve promptly with retryable `TransparentInputNotFound`
///    (without hanging 60 seconds), neither valid child is cached as rejected at the new tip,
///    zero peer misbehavior is recorded, and submitting both children at the new tip succeeds
///    immediately.
#[tokio::test(flavor = "multi_thread")]
async fn mined_parent_cancels_inflight_await_output_without_poisoning_children_at_new_tip(
) -> Result<(), Report> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use zebra_chain::transaction::{test_signing_pq::pq_unlock_script, PqSigningKey, SigHasher};

    let _init_guard = zebra_test::init();

    let nu8 = 10;
    let network =
        zebra_chain::parameters::test_networks::with_activations(ConfiguredActivationHeights {
            nu8: Some(nu8),
            ..Default::default()
        });

    let key = PqSigningKey::from_seed(&[0x73; PqSigningKey::SEED_BYTES]);
    let lock = key.lock();
    let sign_single_pq = |outpoint: OutPoint,
                          prev_coin: transparent::PqOutput,
                          outputs: Vec<transparent::PqOutput>,
                          fee_zats: u64|
     -> zebra_chain::transaction::UnminedTx {
        let unsigned = balanced_v7_tx(
            Vec::new(),
            Vec::new(),
            vec![transparent::PqInput {
                outpoint,
                sequence: u32::MAX,
                unlock_script: transparent::Script::new(&[]),
            }],
            outputs.clone(),
            fee_zats,
        );
        let sighasher = SigHasher::new(
            &unsigned,
            NetworkUpgrade::Nu8,
            Arc::new(Vec::new()),
            Arc::new(vec![(outpoint, prev_coin)]),
        )
        .unwrap();
        let sig = key.sign_pq_input(&sighasher, 0);
        let signed = balanced_v7_tx(
            Vec::new(),
            Vec::new(),
            vec![transparent::PqInput {
                outpoint,
                sequence: u32::MAX,
                unlock_script: pq_unlock_script(&[&sig], &key.body()),
            }],
            outputs,
            fee_zats,
        );
        Arc::new(signed).into()
    };

    let root_outpoint = OutPoint {
        hash: zebra_chain::transaction::Hash([0x81; 32]),
        index: 0,
    };
    let root_coin = transparent::PqOutput::new(Amount::try_from(100_000_000)?, lock);
    let parent_out_0 = transparent::PqOutput::new(Amount::try_from(45_000_000)?, lock);
    let parent_out_1 = transparent::PqOutput::new(Amount::try_from(45_000_000)?, lock);
    let parent = sign_single_pq(
        root_outpoint,
        root_coin,
        vec![parent_out_0, parent_out_1],
        10_000_000,
    );
    let parent_hash = parent.id.mined_id();
    let parent_outpoints = [
        OutPoint::from_usize(parent_hash, 0),
        OutPoint::from_usize(parent_hash, 1),
    ];

    let child_coin = transparent::PqOutput::new(Amount::try_from(40_000_000)?, lock);
    let child = sign_single_pq(
        parent_outpoints[0],
        parent_out_0,
        vec![child_coin],
        5_000_000,
    );
    let sibling = sign_single_pq(
        parent_outpoints[1],
        parent_out_1,
        vec![child_coin],
        5_000_000,
    );

    let parent_mined = Arc::new(AtomicBool::new(false));
    let tip_state = Arc::new(std::sync::Mutex::new((
        Height(nu8 - 1),
        block::Hash([9; 32]),
    )));
    let child_missed_state = Arc::new(tokio::sync::Notify::new());
    let sibling_missed_state = Arc::new(tokio::sync::Notify::new());
    let release_sibling_after_grow = Arc::new(tokio::sync::Notify::new());
    let hold_sibling_once = Arc::new(AtomicBool::new(true));

    let parent_mined_for_state = parent_mined.clone();
    let tip_for_state = tip_state.clone();
    let parent_tx_for_state = parent.transaction.clone();
    let child_missed_for_state = child_missed_state.clone();
    let sibling_missed_for_state = sibling_missed_state.clone();
    let release_sibling_for_state = release_sibling_after_grow.clone();
    let hold_sibling_for_state = hold_sibling_once.clone();

    let state_fn = tower::service_fn(move |req: zs::Request| {
        let parent_tx = parent_tx_for_state.clone();
        let is_parent_mined = parent_mined_for_state.load(Ordering::SeqCst);
        let (cur_height, cur_hash) = *tip_for_state.lock().unwrap();
        let child_missed = child_missed_for_state.clone();
        let sibling_missed = sibling_missed_for_state.clone();
        let release_sibling = release_sibling_for_state.clone();
        let hold_sibling = hold_sibling_for_state.clone();
        async move {
            let rsp = match req {
                zs::Request::Transaction(hash) => zs::Response::Transaction(
                    (is_parent_mined && hash == parent_hash).then_some(parent_tx),
                ),
                zs::Request::Tip => zs::Response::Tip(Some((cur_height, cur_hash))),
                zs::Request::UnspentBestChainUtxo(outpoint) => {
                    let utxo = if is_parent_mined {
                        if outpoint == parent_outpoints[0] {
                            Some(transparent::Utxo::new_pq(parent_out_0, Height(nu8), false))
                        } else if outpoint == parent_outpoints[1] {
                            Some(transparent::Utxo::new_pq(parent_out_1, Height(nu8), false))
                        } else {
                            None
                        }
                    } else if outpoint == root_outpoint {
                        Some(transparent::Utxo::new_pq(root_coin, Height(1), false))
                    } else {
                        if outpoint == parent_outpoints[0] {
                            child_missed.notify_one();
                        } else if outpoint == parent_outpoints[1]
                            && hold_sibling.swap(false, Ordering::SeqCst)
                        {
                            sibling_missed.notify_one();
                            release_sibling.notified().await;
                        }
                        None
                    };
                    zs::Response::UnspentBestChainUtxo(utxo)
                }
                zs::Request::CheckBestChainTipNullifiersAndAnchors(_) => {
                    zs::Response::ValidBestChainTipNullifiersAndAnchors
                }
                other => unreachable!("unexpected state request: {other:?}"),
            };
            Ok::<_, zs::BoxError>(rsp)
        }
    });

    let (mut tips, latest_chain_tip, chain_tip_change) =
        zebra_state::ChainTipSender::new(None, &network);
    let peer_set: MockPeerSet = MockService::build().for_unit_tests();
    let (mempool_setup_tx, mempool_setup_rx) =
        tokio::sync::oneshot::channel::<Buffer<BoxService<Request, Response, BoxError>, Request>>();
    let real_verifier = tx::MempoolTxVerifier::new(&network, state_fn.clone(), mempool_setup_rx);
    let (sync_status, mut recent_syncs) = SyncStatus::new();
    let (misbehavior_tx, mut misbehavior_rx) = tokio::sync::mpsc::channel(10);
    let (mut mempool, mempool_changes, _transaction_verified) = Mempool::new(
        &network,
        &mempool::Config::default(),
        Buffer::new(BoxService::new(peer_set), 1),
        Buffer::new(BoxService::new(state_fn), 10),
        Buffer::new(BoxService::new(real_verifier), 10),
        sync_status,
        latest_chain_tip,
        chain_tip_change,
        misbehavior_tx,
    );
    let mut changes = mempool_changes.subscribe();

    tips.set_best_non_finalized_tip(zebra_state::ChainTipBlock {
        hash: block::Hash([9; 32]),
        height: Height(nu8 - 1),
        time: chrono::Utc::now(),
        transactions: Vec::new(),
        transaction_hashes: Arc::from([]),
        previous_block_hash: block::Hash([8; 32]),
    });
    mempool.enable(&mut recent_syncs).await;

    let mempool_service = Buffer::new(BoxService::new(mempool), 10);
    let _ = mempool_setup_tx.send(mempool_service.clone());

    // Queue `child` via RPC `Request::Queue` (will park inside `PendingOutputs::queue(P:0)`) and
    // `sibling` via `Request::QueueFromPeer` (held right after missing `P:1` in state so its
    // `Request::AwaitOutput(P:1)` arrives right *after* `TipAction::Grow` marks `P` as `Mined`).
    let Response::Queued(mut child_queued) = mempool_service
        .clone()
        .oneshot(Request::Queue(vec![Gossip::Tx(child.clone())]))
        .await
        .unwrap()
    else {
        unreachable!();
    };
    let child_rsp_rx = child_queued.pop().unwrap().expect("child queued");

    let source: std::net::SocketAddr = "203.0.113.77:8233".parse().unwrap();
    mempool_service
        .clone()
        .oneshot(Request::QueueFromPeer {
            candidates: vec![Gossip::Tx(sibling.clone())],
            source,
        })
        .await
        .unwrap();

    timeout(Duration::from_secs(5), child_missed_state.notified())
        .await
        .expect("child reaches UnspentBestChainUtxo before parent is mined");
    timeout(Duration::from_secs(5), sibling_missed_state.notified())
        .await
        .expect("sibling reaches UnspentBestChainUtxo before parent is mined");
    // Give `child` a brief turn to register its `PendingOutputs` waiter on `mempool_service`.
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Mine `parent` in `TipAction::Grow` at `Height(nu8)`.
    parent_mined.store(true, Ordering::SeqCst);
    *tip_state.lock().unwrap() = (Height(nu8), block::Hash([10; 32]));
    tips.set_best_non_finalized_tip(zebra_state::ChainTipBlock {
        hash: block::Hash([10; 32]),
        height: Height(nu8),
        time: chrono::Utc::now(),
        transactions: vec![parent.transaction.clone()],
        transaction_hashes: Arc::from([parent_hash]),
        previous_block_hash: block::Hash([9; 32]),
    });
    mempool_service
        .clone()
        .oneshot(Request::CheckForVerifiedTransactions)
        .await
        .unwrap();

    // Release `sibling` so its `AwaitOutput(P:1)` hits `is_rejected_same_effects(&parent_hash)`
    // after `parent` is already marked `Mined`.
    release_sibling_after_grow.notify_one();

    // `child` must wake immediately from `PendingOutputs::cancel(&parent_hash)` (well under 60s)
    // with retryable `TransparentInputNotFound`.
    let child_initial_err = timeout(Duration::from_secs(3), child_rsp_rx)
        .await
        .expect("mined parent must cancel PendingOutputs without hanging 60s")
        .expect("responder channel open")
        .expect_err("stale-tip attempt that missed parent in state returns retryable Err");
    let mut err_source = child_initial_err.source();
    let mut saw_input_not_found = false;
    while let Some(src) = err_source {
        if src.downcast_ref::<TransactionError>()
            == Some(&TransactionError::TransparentInputNotFound)
        {
            saw_input_not_found = true;
            break;
        }
        err_source = src.source();
    }
    assert!(
        saw_input_not_found,
        "cancelled AwaitOutput must preserve retryable TransparentInputNotFound source: {child_initial_err:?}",
    );

    // Poll `Mempool` until both `child` and `sibling` have completed their failed stale-tip
    // verifications and passed through `poll_ready` (`MempoolChange::invalidated`).
    timeout(Duration::from_secs(5), async {
        let mut drained_failures = HashSet::new();
        loop {
            mempool_service
                .clone()
                .oneshot(Request::CheckForVerifiedTransactions)
                .await
                .unwrap();
            while let Ok(change) = changes.try_recv() {
                if change.kind() == zebra_node_services::mempool::MempoolChangeKind::Invalidated {
                    drained_failures.extend(change.into_tx_ids());
                }
            }
            if drained_failures.contains(&child.id) && drained_failures.contains(&sibling.id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both in-flight stale-tip verifications must finish without hanging 60s");

    // Neither `child` nor `sibling` may be poisoned in `RejectedTransactionIds` at the new tip!
    let Response::RejectedTransactionIds(rejected_at_new_tip) = mempool_service
        .clone()
        .oneshot(Request::RejectedTransactionIds(HashSet::from([
            child.id, sibling.id,
        ])))
        .await
        .unwrap()
    else {
        unreachable!();
    };
    assert!(
        rejected_at_new_tip.is_empty(),
        "valid children racing parent block commit must not be cached as rejected at the new tip: {rejected_at_new_tip:?}",
    );
    assert!(
        misbehavior_rx.try_recv().is_err(),
        "mined-parent AwaitOutput race must not score peer misbehavior",
    );

    // Submitting `child` and `sibling` at the new tip (`Height(nu8)`) must succeed immediately!
    while changes.try_recv().is_ok() {}
    for valid_child in [&child, &sibling] {
        let Response::Queued(mut queued) = mempool_service
            .clone()
            .oneshot(Request::Queue(vec![Gossip::Tx(valid_child.clone())]))
            .await
            .unwrap()
        else {
            unreachable!();
        };
        let rsp_rx = queued
            .pop()
            .unwrap()
            .expect("re-submission at new tip must not be rejected or AlreadyQueued");
        // Drive queue check once verification notifies or completes.
        let verify_fut = async {
            loop {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let _ = mempool_service
                    .clone()
                    .oneshot(Request::CheckForVerifiedTransactions)
                    .await;
            }
        };
        let admit_res = tokio::select! {
            res = timeout(Duration::from_secs(10), rsp_rx) => res,
            _ = verify_fut => unreachable!(),
        };
        admit_res
            .expect("child verification at new tip finishes")
            .expect("responder channel open")
            .expect("valid child must be admitted at new tip once parent is mined");
    }

    let Response::TransactionIds(admitted_ids) = mempool_service
        .clone()
        .oneshot(Request::TransactionIds)
        .await
        .unwrap()
    else {
        unreachable!();
    };
    assert_eq!(admitted_ids, HashSet::from([child.id, sibling.id]));

    Ok(())
}
