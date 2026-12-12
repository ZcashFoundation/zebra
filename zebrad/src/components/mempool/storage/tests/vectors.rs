//! Fixed test vectors for mempool storage.

#![allow(clippy::unwrap_in_result)]

use std::iter;

use color_eyre::eyre::Result;

use transparent::OutPoint;
use zebra_chain::{
    amount::{Amount, NonNegative},
    block::{Block, Height},
    parameters::{test_networks, Network},
    transaction::LockTime,
};

use zebra_chain::transparent;

use crate::components::mempool::{storage::*, Mempool};

/// Eviction memory time used for tests. Most tests won't care about this
/// so we use a large enough value that will never be reached in the tests.
const EVICTION_MEMORY_TIME: Duration = Duration::from_secs(60 * 60);

/// Transaction count used in some tests to derive the mempool test size.
const MEMPOOL_TX_COUNT: usize = 4;

#[test]
fn mempool_storage_crud_exact_mainnet() {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;

    // Create an empty storage instance
    let mut storage: Storage = Storage::new(&config::Config {
        tx_cost_limit: u64::MAX,
        eviction_memory_time: EVICTION_MEMORY_TIME,
        ..Default::default()
    });

    // Get one (1) unmined transaction
    let unmined_tx = network
        .unmined_transactions_in_blocks(..)
        .next_back()
        .expect("at least one unmined transaction");

    // Insert unmined tx into the mempool.
    let _ = storage.insert(unmined_tx.clone(), Vec::new(), None);

    // Check that it is in the mempool, and not rejected.
    assert!(storage.contains_transaction_exact(&unmined_tx.transaction.id.mined_id()));

    // Remove tx
    let removal_count = storage.remove_exact(&iter::once(unmined_tx.transaction.id).collect());

    // Check that it is /not/ in the mempool.
    assert_eq!(removal_count, 1);
    assert!(!storage.contains_transaction_exact(&unmined_tx.transaction.id.mined_id()));
}

#[test]
fn mempool_storage_transactions_exact_matches_witnessed_id() {
    let _init_guard = zebra_test::init();
    let mut storage = Storage::new(&config::Config::default());
    let unmined_tx = Network::Mainnet
        .unmined_transactions_in_blocks(..)
        .rev()
        .find(|tx| matches!(tx.transaction.id, UnminedTxId::Witnessed(_)))
        .expect("block test vectors contain a witnessed transaction");
    let exact_id = unmined_tx.transaction.id;
    let mut mismatched_id = exact_id;
    mismatched_id
        .auth_digest_mut()
        .expect("witnessed transactions have an authorization digest")
        .0[0] ^= 1;

    assert_eq!(
        storage.insert(unmined_tx.clone(), Vec::new(), None),
        Ok(exact_id)
    );
    assert_eq!(
        storage
            .transactions_exact([exact_id].into())
            .collect::<Vec<_>>(),
        vec![&unmined_tx.transaction]
    );
    assert!(storage
        .transactions_exact([mismatched_id].into())
        .next()
        .is_none());
    assert_eq!(
        storage
            .transactions_exact([exact_id, mismatched_id].into())
            .collect::<Vec<_>>(),
        vec![&unmined_tx.transaction]
    );
}

#[test]
fn mempool_storage_basic() -> Result<()> {
    let _init_guard = zebra_test::init();

    // Test multiple times to catch intermittent bugs since eviction is randomized
    for _ in 0..10 {
        for network in test_networks::public() {
            mempool_storage_basic_for_network(network)?;
        }
    }

    Ok(())
}

fn mempool_storage_basic_for_network(network: Network) -> Result<()> {
    // Get transactions from the first 10 blocks of the Zcash blockchain
    let unmined_transactions: Vec<_> = network.unmined_transactions_in_blocks(..=10).collect();

    assert!(
        MEMPOOL_TX_COUNT < unmined_transactions.len(),
        "inconsistent MEMPOOL_TX_COUNT value for this test; decrease it"
    );

    // Use the sum of the costs of the first `MEMPOOL_TX_COUNT` transactions
    // as the cost limit
    let tx_cost_limit = unmined_transactions
        .iter()
        .take(MEMPOOL_TX_COUNT)
        .map(|tx| tx.cost())
        .sum();

    // Create an empty storage
    let mut storage: Storage = Storage::new(&config::Config {
        tx_cost_limit,
        ..Default::default()
    });

    // Insert them all to the storage
    let mut maybe_inserted_transactions = Vec::new();
    let mut some_rejected_transactions = Vec::new();
    for unmined_transaction in unmined_transactions.clone() {
        let result = storage.insert(unmined_transaction.clone(), Vec::new(), None);
        match result {
            Ok(_) => {
                // While the transaction was inserted here, it can be rejected later.
                maybe_inserted_transactions.push(unmined_transaction);
            }
            Err(_) => {
                // Other transactions can be rejected on a successful insert,
                // so not all rejected transactions will be added.
                // Note that `some_rejected_transactions` can be empty since `insert` only
                // returns a rejection error if the transaction being inserted is the one
                // that was randomly evicted.
                some_rejected_transactions.push(unmined_transaction);
            }
        }
    }
    // Since transactions are rejected randomly we can't test exact numbers.
    // We know the first MEMPOOL_TX_COUNT must have been inserted successfully.
    assert!(maybe_inserted_transactions.len() >= MEMPOOL_TX_COUNT);
    assert_eq!(
        some_rejected_transactions.len() + maybe_inserted_transactions.len(),
        unmined_transactions.len()
    );

    // Test if the actual number of inserted/rejected transactions is consistent.
    assert!(storage.verified.transaction_count() <= maybe_inserted_transactions.len());
    assert!(storage.rejected_transaction_count() >= some_rejected_transactions.len());

    // Test if rejected transactions were actually rejected.
    for tx in some_rejected_transactions.iter() {
        assert!(!storage.contains_transaction_exact(&tx.transaction.id.mined_id()));
    }

    // Query all the ids we have for rejected, get back `total - MEMPOOL_SIZE`
    let all_ids: HashSet<UnminedTxId> = unmined_transactions
        .iter()
        .map(|tx| tx.transaction.id)
        .collect();

    // Convert response to a `HashSet`, because the order of the response doesn't matter.
    let all_rejected_ids: HashSet<UnminedTxId> = storage.rejected_transactions(all_ids).collect();

    let some_rejected_ids = some_rejected_transactions
        .iter()
        .map(|tx| tx.transaction.id)
        .collect::<HashSet<_>>();

    // Test if the rejected transactions we have are a subset of the actually
    // rejected transactions.
    assert!(some_rejected_ids.is_subset(&all_rejected_ids));

    Ok(())
}

#[test]
fn mempool_storage_crud_same_effects_mainnet() {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;

    // Create an empty storage instance
    let mut storage: Storage = Storage::new(&config::Config {
        tx_cost_limit: 160_000_000,
        eviction_memory_time: EVICTION_MEMORY_TIME,
        ..Default::default()
    });

    // Get one (1) unmined transaction
    let unmined_tx_1 = network
        .unmined_transactions_in_blocks(..)
        .next_back()
        .expect("at least one unmined transaction");

    // Insert unmined tx into the mempool.
    let _ = storage.insert(unmined_tx_1.clone(), Vec::new(), None);

    // Check that it is in the mempool, and not rejected.
    assert!(storage.contains_transaction_exact(&unmined_tx_1.transaction.id.mined_id()));

    // Reject and remove mined tx
    let removal_count = storage
        .reject_and_remove_same_effects(
            &iter::once(unmined_tx_1.transaction.id.mined_id()).collect(),
            vec![unmined_tx_1.transaction.transaction.clone()],
        )
        .total_len();

    // Check that it is /not/ in the mempool as a verified transaction.
    assert_eq!(removal_count, 1);
    assert!(!storage.contains_transaction_exact(&unmined_tx_1.transaction.id.mined_id()));

    // Check that it's rejection is cached in the chain_rejected_same_effects' `Mined` eviction list.
    assert_eq!(
        storage.rejection_error(&unmined_tx_1.transaction.id),
        Some(SameEffectsChainRejectionError::Mined.into())
    );
    assert_eq!(
        storage.insert(unmined_tx_1, Vec::new(), None),
        Err(SameEffectsChainRejectionError::Mined.into())
    );

    // Get a different unmined transaction
    let unmined_tx_2 = network
        .unmined_transactions_in_blocks(1..)
        .find(|tx| {
            tx.transaction
                .transaction
                .spent_outpoints()
                .next()
                .is_some()
        })
        .expect("at least one unmined transaction with at least 1 spent outpoint");

    // Insert unmined tx into the mempool.
    assert_eq!(
        storage.insert(unmined_tx_2.clone(), Vec::new(), None),
        Ok(unmined_tx_2.transaction.id)
    );

    // Check that it is in the mempool, and not rejected.
    assert!(storage.contains_transaction_exact(&unmined_tx_2.transaction.id.mined_id()));

    // Reject and remove duplicate spend tx
    let removal_count = storage
        .reject_and_remove_same_effects(
            &HashSet::new(),
            vec![unmined_tx_2.transaction.transaction.clone()],
        )
        .total_len();

    // Check that it is /not/ in the mempool as a verified transaction.
    assert_eq!(removal_count, 1);
    assert!(!storage.contains_transaction_exact(&unmined_tx_2.transaction.id.mined_id()));

    // Check that it's rejection is cached in the chain_rejected_same_effects' `SpendConflict` eviction list.
    assert_eq!(
        storage.rejection_error(&unmined_tx_2.transaction.id),
        Some(SameEffectsChainRejectionError::DuplicateSpend.into())
    );
    assert_eq!(
        storage.insert(unmined_tx_2, Vec::new(), None),
        Err(SameEffectsChainRejectionError::DuplicateSpend.into())
    );
}

#[test]
fn mempool_expired_basic() -> Result<()> {
    let _init_guard = zebra_test::init();
    for network in test_networks::public() {
        mempool_expired_basic_for_network(network)?;
    }
    Ok(())
}

fn mempool_expired_basic_for_network(network: Network) -> Result<()> {
    // Create an empty storage
    let mut storage: Storage = Storage::new(&config::Config {
        tx_cost_limit: 160_000_000,
        eviction_memory_time: EVICTION_MEMORY_TIME,
        ..Default::default()
    });

    let block: Block = network.test_block(982681, 925483).unwrap();

    // Get a test transaction
    let tx = &*(block.transactions[1]).clone();

    // Change the expiration height of the test transaction
    let mut tx = tx.clone();
    tx.set_expiry_height(zebra_chain::block::Height(1));

    let tx_id = tx.unmined_id();

    // Insert the transaction into the mempool, with a fake zero miner fee and sigops
    storage.insert(
        VerifiedUnminedTx::new(
            std::sync::Arc::new(tx).into(),
            Amount::try_from(1_000_000).expect("valid amount"),
            0,
            0,
            std::sync::Arc::new(vec![]),
        )
        .expect("verification should pass"),
        Vec::new(),
        None,
    )?;

    assert_eq!(storage.transaction_count(), 1);

    // Get everything available in mempool now
    let everything_in_mempool: HashSet<UnminedTxId> = storage.tx_ids().collect();
    assert_eq!(everything_in_mempool.len(), 1);
    assert!(everything_in_mempool.contains(&tx_id));

    // remove_expired_transactions() will return what was removed
    let expired = storage.remove_expired_transactions(Height(1));
    assert!(expired.contains(&tx_id));
    let everything_in_mempool: HashSet<UnminedTxId> = storage.tx_ids().collect();
    assert_eq!(everything_in_mempool.len(), 0);

    // No transaction will be sent to peers
    let send_to_peers = Mempool::remove_expired_from_peer_list(&everything_in_mempool, &expired);
    assert_eq!(send_to_peers.len(), 0);

    Ok(())
}

/// Check that the transaction dependencies are updated when transactions with spent mempool outputs
/// are inserted into storage, and that the `Storage.remove()` method also removes any transactions
/// that directly or indirectly spend outputs of a removed transaction.
#[test]
fn mempool_removes_dependent_transactions() -> Result<()> {
    let network = Network::Mainnet;

    // Create an empty storage
    let mut storage: Storage = Storage::new(&config::Config {
        tx_cost_limit: 160_000_000,
        eviction_memory_time: EVICTION_MEMORY_TIME,
        ..Default::default()
    });

    let unmined_txs_with_transparent_outputs = || {
        network.unmined_transactions_in_blocks(..).filter(|tx| {
            // treat outputs < 100 zatoshis as "dust" for these tests, we want them out
            let dust_threshold: Amount<NonNegative> =
                Amount::try_from(100u64).expect("valid amount");
            !tx.transaction.transaction.outputs().is_empty()
                && tx
                    .transaction
                    .transaction
                    .outputs()
                    .iter()
                    .all(|out| out.value >= dust_threshold)
        })
    };

    let mut fake_spent_outpoints: Vec<OutPoint> = Vec::new();
    let mut expected_transaction_dependencies = HashMap::new();
    let mut expected_transaction_dependents = HashMap::new();
    for unmined_tx in unmined_txs_with_transparent_outputs() {
        let tx_id = unmined_tx.transaction.id.mined_id();
        let num_outputs = unmined_tx.transaction.transaction.outputs().len();

        if let Some(&fake_spent_outpoint) = fake_spent_outpoints.first() {
            expected_transaction_dependencies
                .insert(tx_id, [fake_spent_outpoint.hash].into_iter().collect());
            expected_transaction_dependents
                .insert(fake_spent_outpoint.hash, [tx_id].into_iter().collect());
        }

        storage
            .insert(unmined_tx.clone(), fake_spent_outpoints, None)
            .expect("should insert transaction");

        // Add up to 5 of this transaction's outputs as fake spent outpoints for the next transaction
        fake_spent_outpoints = (0..num_outputs.min(5))
            .map(|i| OutPoint::from_usize(tx_id, i))
            .collect();
    }

    assert_eq!(
        storage.transaction_dependencies().dependencies().len(),
        unmined_txs_with_transparent_outputs()
            .count()
            .checked_sub(1)
            .expect("at least one unmined transaction with transparent outputs"),
        "should have an entry all inserted txns except the first one"
    );

    assert_eq!(
        storage.transaction_dependencies().dependencies(),
        &expected_transaction_dependencies,
        "should have expected transaction dependencies"
    );

    assert_eq!(
        storage.transaction_dependencies().dependents(),
        &expected_transaction_dependents,
        "should have expected transaction dependents"
    );

    // Remove the first transaction and check that everything in storage is emptied.
    let first_tx = unmined_txs_with_transparent_outputs()
        .next()
        .expect("at least one unmined transaction with transparent outputs");

    let expected_num_removed = storage.transaction_count();
    let num_removed = storage.remove_exact(&[first_tx.transaction.id].into_iter().collect());

    assert_eq!(
        num_removed, expected_num_removed,
        "remove_exact should total storage transaction count"
    );

    assert!(
        storage.transaction_dependencies().dependencies().is_empty(),
        "tx deps should be empty"
    );

    assert_eq!(
        storage.transaction_count(),
        0,
        "verified set should be empty"
    );

    Ok(())
}

// ---- Policy function unit tests ----

use super::super::policy::{p2pk_lock_script, p2pkh_lock_script, p2sh_lock_script};

#[test]
fn standard_script_kind_classifies_p2pkh() {
    let _init_guard = zebra_test::init();
    let script = p2pkh_lock_script(&[0xaa; 20]);
    let kind = super::super::policy::standard_script_kind(&script);
    assert!(
        matches!(
            kind,
            Some(zcash_script::solver::ScriptKind::PubKeyHash { .. })
        ),
        "P2PKH script should be classified as PubKeyHash"
    );
}

#[test]
fn standard_script_kind_classifies_p2sh() {
    let _init_guard = zebra_test::init();
    let script = p2sh_lock_script(&[0xbb; 20]);
    let kind = super::super::policy::standard_script_kind(&script);
    assert!(
        matches!(
            kind,
            Some(zcash_script::solver::ScriptKind::ScriptHash { .. })
        ),
        "P2SH script should be classified as ScriptHash"
    );
}

#[test]
fn standard_script_kind_classifies_op_return() {
    let _init_guard = zebra_test::init();
    // OP_RETURN followed by data
    let script = transparent::Script::new(&[0x6a, 0x04, 0xde, 0xad, 0xbe, 0xef]);
    let kind = super::super::policy::standard_script_kind(&script);
    assert!(
        matches!(
            kind,
            Some(zcash_script::solver::ScriptKind::NullData { .. })
        ),
        "OP_RETURN script should be classified as NullData"
    );
}

#[test]
fn standard_script_kind_classifies_p2pk() {
    let _init_guard = zebra_test::init();
    // Compressed pubkey starts with 0x02 or 0x03
    let mut pubkey = [0x02; 33];
    pubkey[1..].fill(0xaa);
    let script = p2pk_lock_script(&pubkey);
    let kind = super::super::policy::standard_script_kind(&script);
    assert!(
        matches!(kind, Some(zcash_script::solver::ScriptKind::PubKey { .. })),
        "P2PK script should be classified as PubKey"
    );
}

#[test]
fn standard_script_kind_rejects_nonstandard() {
    let _init_guard = zebra_test::init();
    // Random garbage bytes should not be a standard script
    let script = transparent::Script::new(&[0xff, 0xfe, 0xfd]);
    let kind = super::super::policy::standard_script_kind(&script);
    assert!(
        kind.is_none(),
        "non-standard script should be classified as None"
    );
}

// ---- Post-quantum (PQ) relay policy ----

/// Returns the Bonsai lock with every commitment byte set to `byte`.
fn bonsai_lock(byte: u8) -> transparent::PqLock {
    let mut key = [byte; transparent::PQ_LOOKUP_KEY_BYTES];
    key[..2].copy_from_slice(&[0, 1]);
    transparent::PqLock::from_lookup_key(&key).expect("format 0 and Bonsai are defined")
}

/// Returns a verified V7 transaction that spends the post-quantum (PQ) coin at `outpoint` with
/// a `script_len`-byte input script, into one PQ output of `pq_value` zatoshis. Its PQ input
/// checks one signature, and it pays a fee of 1,000,000 zatoshis, which is above the ZIP 317
/// fee of the largest input script here.
fn verified_pq_spend(
    outpoint: OutPoint,
    script_len: usize,
    pq_value: u64,
    expiry_height: u32,
) -> VerifiedUnminedTx {
    let transaction = Transaction::test_v7(
        Vec::new(),
        Vec::new(),
        vec![transparent::PqInput {
            outpoint,
            sequence: u32::MAX,
            unlock_script: transparent::Script::new(&vec![0; script_len]),
        }],
        vec![transparent::PqOutput::new(
            pq_value.try_into().expect("a valid amount"),
            bonsai_lock(0),
        )],
        LockTime::unlocked(),
        Height(expiry_height),
    );

    VerifiedUnminedTx::new(
        Arc::new(transaction).into(),
        Amount::try_from(1_000_000).expect("a valid amount"),
        0,
        1,
        Arc::new(Vec::new()),
    )
    .expect("the transaction pays its ZIP 317 fee")
}

/// The PQ coin that the PQ spends in these tests name.
const PQ_OUTPOINT: OutPoint = OutPoint {
    hash: transaction::Hash([0x33; 32]),
    index: 0,
};

/// Returns the standardness error of inserting `tx` into an empty mempool, if any.
fn insert_error(tx: VerifiedUnminedTx) -> Option<MempoolError> {
    Storage::new(&config::Config::default())
        .insert(tx, Vec::new(), None)
        .err()
}

/// The mempool stores a transaction of up to 320,000 bytes, and rejects one byte more, whether or
/// not the transaction carries post-quantum transparent inputs ([ZIP 273]).
///
/// [ZIP 273]: https://zips.z.cash/zip-0273#relay-policy
#[test]
fn mempool_limit_transaction_size() {
    let _init_guard = zebra_test::init();

    assert_eq!(policy::MAX_STANDARD_TX_SIZE, 320_000);

    // Two PQ inputs whose scripts are each within the 166,912-byte per-input limit, sized so the
    // whole serialized transaction is 320,000 vs 320,001 bytes.
    let second_outpoint = OutPoint {
        hash: transaction::Hash([0x34; 32]),
        index: 0,
    };
    let pq_tx_of_size = |target_size: usize| -> VerifiedUnminedTx {
        let first_len = 160_000;
        let probe_second_len = 159_000;
        let build = |second_len: usize| -> UnminedTx {
            Arc::new(Transaction::test_v7(
                Vec::new(),
                Vec::new(),
                vec![
                    transparent::PqInput {
                        outpoint: PQ_OUTPOINT,
                        sequence: u32::MAX,
                        unlock_script: transparent::Script::new(&vec![0; first_len]),
                    },
                    transparent::PqInput {
                        outpoint: second_outpoint,
                        sequence: u32::MAX,
                        unlock_script: transparent::Script::new(&vec![0; second_len]),
                    },
                ],
                vec![transparent::PqOutput::new(
                    Amount::try_from(10_000).expect("a valid amount"),
                    bonsai_lock(0),
                )],
                LockTime::unlocked(),
                Height(100),
            ))
            .into()
        };
        let probe = build(probe_second_len);
        let second_len = probe_second_len + target_size - probe.size;
        assert!(second_len <= policy::MAX_STANDARD_PQ_SCRIPTSIG_SIZE);
        let unmined = build(second_len);
        assert_eq!(unmined.size, target_size);
        let fee = unmined.conventional_fee;
        VerifiedUnminedTx::new(unmined, fee, 0, 2, Arc::new(Vec::new()))
            .expect("the transaction pays its ZIP 317 fee")
    };

    let at_limit = pq_tx_of_size(policy::MAX_STANDARD_TX_SIZE);
    let oversized = pq_tx_of_size(policy::MAX_STANDARD_TX_SIZE + 1);
    assert_eq!(
        check_standard_transaction_size(&at_limit.transaction),
        Ok(())
    );
    assert_eq!(
        check_standard_transaction_size(&oversized.transaction),
        Err(NonStandardTransactionError::TransactionTooLarge),
    );
    assert_eq!(insert_error(at_limit), None);
    assert_eq!(
        insert_error(oversized),
        Some(MempoolError::NonStandardTransaction(
            NonStandardTransactionError::TransactionTooLarge
        )),
    );

    // ZIP 273 applies the 320,000-byte limit to all transactions, including legacy transactions
    // with no PQ inputs. Each standard P2PKH output serializes to 34 bytes.
    let v4_with_outputs = |output_count: usize| -> VerifiedUnminedTx {
        let output = transparent::Output::new(
            Amount::try_from(10_000).expect("a valid amount"),
            p2pkh_lock_script(&[0x11; 20]),
        );
        let unmined: UnminedTx = Arc::new(Transaction::test_v4(
            Vec::new(),
            vec![output; output_count],
            LockTime::unlocked(),
            Height(100),
        ))
        .into();
        let fee = unmined.conventional_fee;
        // Use 0 sigops so the 320,000-byte transaction size rule is tested independently of the
        // 4,000-sigop limit.
        VerifiedUnminedTx::new(unmined, fee, 0, 0, Arc::new(Vec::new()))
            .expect("the transaction pays its ZIP 317 fee")
    };
    let legacy_under = v4_with_outputs(policy::MAX_STANDARD_TX_SIZE / 34 - 2);
    assert!(legacy_under.transaction.size <= policy::MAX_STANDARD_TX_SIZE);
    assert_eq!(insert_error(legacy_under), None);

    let legacy_over = v4_with_outputs(policy::MAX_STANDARD_TX_SIZE / 34 + 1);
    assert!(legacy_over.transaction.size > policy::MAX_STANDARD_TX_SIZE);
    assert_eq!(
        insert_error(legacy_over),
        Some(MempoolError::NonStandardTransaction(
            NonStandardTransactionError::TransactionTooLarge
        )),
    );
}

/// The mempool stores a PQ input script of up to 166,912 bytes, and rejects one byte more.
/// The legacy scriptSig limit of 1,650 bytes doesn't apply to PQ inputs.
#[test]
fn mempool_limit_pq_input_script_size() {
    let _init_guard = zebra_test::init();

    assert_eq!(policy::MAX_STANDARD_PQ_SCRIPTSIG_SIZE, 166_912);
    assert_eq!(
        insert_error(verified_pq_spend(PQ_OUTPOINT, 166_912, 10_000, 100)),
        None
    );
    assert_eq!(
        insert_error(verified_pq_spend(PQ_OUTPOINT, 166_913, 10_000, 100)),
        Some(MempoolError::NonStandardTransaction(
            NonStandardTransactionError::ScriptSigTooLarge
        )),
    );
}

/// A PQ output below 57 zatoshis is dust: the legacy dust formula applied to its 42 bytes.
#[test]
fn mempool_reject_dust_pq_output() {
    let _init_guard = zebra_test::init();

    for dust in [0, 56] {
        assert_eq!(
            insert_error(verified_pq_spend(PQ_OUTPOINT, 1_000, dust, 100)),
            Some(MempoolError::NonStandardTransaction(
                NonStandardTransactionError::IsDust
            )),
            "{dust} zatoshis",
        );
    }
    assert_eq!(
        insert_error(verified_pq_spend(PQ_OUTPOINT, 1_000, 57, 100)),
        None
    );

    // The mempool checks outputs before it verifies a transaction, with the same function.
    let dust = verified_pq_spend(PQ_OUTPOINT, 1_000, 56, 100);
    assert_eq!(
        check_standard_outputs(
            &dust.transaction.transaction,
            config::DEFAULT_MAX_DATACARRIER_BYTES
        ),
        Err(NonStandardTransactionError::IsDust),
    );
}

/// The sigop limit counts the signature checks of a transaction without legacy inputs, such as
/// one whose inputs are all PQ. The verifier counts PQ checks as P2SH sigops.
#[test]
fn mempool_reject_too_many_sigops_without_legacy_spent_outputs() {
    let _init_guard = zebra_test::init();

    let mut tx = verified_pq_spend(PQ_OUTPOINT, 1_000, 10_000, 100);
    assert!(tx.spent_outputs.is_empty());
    tx.p2sh_sigop_count = policy::MAX_STANDARD_TX_SIGOPS;
    assert_eq!(insert_error(tx.clone()), None);

    tx.p2sh_sigop_count += 1;
    assert_eq!(
        insert_error(tx),
        Some(MempoolError::NonStandardTransaction(
            NonStandardTransactionError::TooManySigops
        )),
    );
}

/// Two mempool transactions can't spend one coin, whether their inputs are PQ, or one is legacy
/// and one is PQ. A mined transaction whose PQ input spends the coin removes the mempool
/// transaction that spends it.
#[test]
fn mempool_rejects_pq_and_cross_kind_double_spend_conflicts() {
    let _init_guard = zebra_test::init();

    let first_pq = verified_pq_spend(PQ_OUTPOINT, 1_000, 10_000, 100);
    let rival_pq = verified_pq_spend(PQ_OUTPOINT, 1_000, 10_000, 101);
    let mined_pq = verified_pq_spend(PQ_OUTPOINT, 1_000, 10_000, 102);

    let legacy_rival = VerifiedUnminedTx::new(
        Arc::new(Transaction::test_v7(
            vec![transparent::Input::PrevOut {
                outpoint: PQ_OUTPOINT,
                unlock_script: transparent::Script::new(&[0x51, 0x51]),
                sequence: u32::MAX,
            }],
            vec![transparent::Output::new(
                Amount::try_from(10_000).expect("a valid amount"),
                p2pkh_lock_script(&[0x22; 20]),
            )],
            Vec::new(),
            Vec::new(),
            LockTime::unlocked(),
            Height(200),
        ))
        .into(),
        Amount::try_from(10_000).expect("a valid amount"),
        1,
        0,
        Arc::new(vec![transparent::Output::new(
            Amount::try_from(20_000).expect("a valid amount"),
            p2pkh_lock_script(&[0x23; 20]),
        )]),
    )
    .expect("the transaction pays its ZIP 317 fee");

    let mut storage = Storage::new(&config::Config::default());
    assert_eq!(
        storage.insert(first_pq.clone(), Vec::new(), None),
        Ok(first_pq.transaction.id),
    );

    for rival in [rival_pq, legacy_rival] {
        assert_eq!(
            storage.insert(rival, Vec::new(), None),
            Err(SameEffectsTipRejectionError::SpendConflict.into()),
        );
    }

    let removed = storage.reject_and_remove_same_effects(
        &HashSet::new(),
        vec![mined_pq.transaction.transaction.clone()],
    );
    assert_eq!(
        removed.invalidated,
        HashSet::from([first_pq.transaction.id])
    );
    assert_eq!(
        storage.rejection_error(&first_pq.transaction.id),
        Some(SameEffectsChainRejectionError::DuplicateSpend.into()),
    );
}

/// Mempool storage indexes PQ outputs after legacy outputs in `created_outputs`, allows a child
/// transaction to depend on an unmined PQ output, and transitively removes the child and its
/// created outputs when the parent is removed.
#[test]
fn mempool_tracks_created_pq_outputs_and_transitive_removal() {
    let _init_guard = zebra_test::init();

    let legacy_out = transparent::Output::new(
        Amount::try_from(10_000).expect("a valid amount"),
        p2pkh_lock_script(&[0x31; 20]),
    );
    let pq_out = transparent::PqOutput::new(
        Amount::try_from(10_000).expect("a valid amount"),
        bonsai_lock(1),
    );
    let parent = VerifiedUnminedTx::new(
        Arc::new(Transaction::test_v7(
            Vec::new(),
            vec![legacy_out.clone()],
            vec![transparent::PqInput {
                outpoint: PQ_OUTPOINT,
                sequence: u32::MAX,
                unlock_script: transparent::Script::new(&vec![0; 1_000]),
            }],
            vec![pq_out],
            LockTime::unlocked(),
            Height(100),
        ))
        .into(),
        Amount::try_from(1_000_000).expect("a valid amount"),
        0,
        1,
        Arc::new(Vec::new()),
    )
    .expect("the transaction pays its ZIP 317 fee");
    let parent_hash = parent.transaction.id.mined_id();
    // `parent` creates 1 legacy output (index 0) and 1 PQ output (index 1).
    let parent_legacy_outpoint = OutPoint::from_usize(parent_hash, 0);
    let parent_pq_outpoint = OutPoint::from_usize(parent_hash, 1);

    // `verified_pq_spend` has 0 legacy outputs, so its PQ output is index 0.
    let child = verified_pq_spend(parent_pq_outpoint, 1_000, 9_000, 100);
    let child_hash = child.transaction.id.mined_id();
    let child_pq_outpoint = OutPoint::from_usize(child_hash, 0);

    // Inserting the child before the parent is in storage fails with MissingOutput.
    assert_eq!(
        Storage::new(&config::Config::default()).insert(
            child.clone(),
            vec![parent_pq_outpoint],
            None
        ),
        Err(SameEffectsTipRejectionError::MissingOutput.into()),
    );

    let mut storage = Storage::new(&config::Config::default());
    assert_eq!(
        storage.insert(parent.clone(), Vec::new(), None),
        Ok(parent.transaction.id),
    );
    assert_eq!(
        storage.created_output(&parent_legacy_outpoint),
        Some(transparent::CreatedOutput::Legacy(legacy_out)),
    );
    assert_eq!(
        storage.created_output(&parent_pq_outpoint),
        Some(transparent::CreatedOutput::Pq(pq_out)),
    );

    assert_eq!(
        storage.insert(child.clone(), vec![parent_pq_outpoint], None),
        Ok(child.transaction.id),
    );
    assert_eq!(storage.transaction_count(), 2);
    assert_eq!(
        storage
            .transaction_dependencies()
            .direct_dependencies(&child_hash),
        HashSet::from([parent_hash]),
    );
    assert!(storage.created_output(&child_pq_outpoint).is_some());

    // Removing the parent transitively removes the child and cleans up both transactions' outputs.
    storage.remove_exact(&HashSet::from([parent.transaction.id]));
    assert_eq!(storage.transaction_count(), 0);
    assert_eq!(storage.created_output(&parent_legacy_outpoint), None);
    assert_eq!(storage.created_output(&parent_pq_outpoint), None);
    assert_eq!(storage.created_output(&child_pq_outpoint), None);
}

/// When ZIP-401 eviction selects an unmined 320,000-byte PQ parent whose outputs are spent by a
/// 320,000-byte 0-conf PQ child:
/// - only the randomly selected primary victim is added to `RandomlyEvicted` (60m chain-scoped);
/// - transitively evicted dependents receive a tip-scoped `MissingOutput` rejection cleared on the
///   next block;
/// - if inserting the child triggered eviction of its own ancestor, `insert` returns `Err` instead
///   of falsely reporting `Ok`; and
/// - `insert_and_evict` reports only previously admitted residents that were evicted.
#[test]
fn mempool_transitive_pq_eviction_rejects_dependents_per_tip_and_reports_evicted_residents() {
    let _init_guard = zebra_test::init();

    let pq_tx_320k = |outpoints: [OutPoint; 2], lock_byte: u8| -> VerifiedUnminedTx {
        let first_len = 160_000;
        let probe_second_len = 159_000;
        let build = |second_len: usize| -> UnminedTx {
            Arc::new(Transaction::test_v7(
                Vec::new(),
                Vec::new(),
                vec![
                    transparent::PqInput {
                        outpoint: outpoints[0],
                        sequence: u32::MAX,
                        unlock_script: transparent::Script::new(&vec![lock_byte; first_len]),
                    },
                    transparent::PqInput {
                        outpoint: outpoints[1],
                        sequence: u32::MAX,
                        unlock_script: transparent::Script::new(&vec![lock_byte; second_len]),
                    },
                ],
                vec![
                    transparent::PqOutput::new(
                        Amount::try_from(20_000).expect("a valid amount"),
                        bonsai_lock(lock_byte),
                    ),
                    transparent::PqOutput::new(
                        Amount::try_from(20_000).expect("a valid amount"),
                        bonsai_lock(lock_byte.wrapping_add(1)),
                    ),
                ],
                LockTime::unlocked(),
                Height(200),
            ))
            .into()
        };
        let probe = build(probe_second_len);
        let second_len = probe_second_len + policy::MAX_STANDARD_TX_SIZE - probe.size;
        assert!(second_len <= policy::MAX_STANDARD_PQ_SCRIPTSIG_SIZE);
        let unmined = build(second_len);
        assert_eq!(unmined.size, policy::MAX_STANDARD_TX_SIZE);
        let fee = unmined.conventional_fee;
        VerifiedUnminedTx::new(unmined, fee, 0, 2, Arc::new(Vec::new()))
            .expect("the transaction pays its ZIP 317 fee")
    };

    let parent = pq_tx_320k(
        [
            PQ_OUTPOINT,
            OutPoint {
                hash: transaction::Hash([0x34; 32]),
                index: 0,
            },
        ],
        0x11,
    );
    let parent_id = parent.transaction.id;
    let parent_hash = parent_id.mined_id();
    let parent_outpoints = [
        OutPoint::from_usize(parent_hash, 0),
        OutPoint::from_usize(parent_hash, 1),
    ];

    let child = pq_tx_320k(parent_outpoints, 0x22);
    let child_id = child.transaction.id;
    let child_hash = child_id.mined_id();
    let child_outpoint = OutPoint::from_usize(child_hash, 0);

    assert_eq!(parent.cost(), 320_000);
    assert_eq!(child.cost(), 320_000);

    // 1. `tx_cost_limit = 320_000`: `parent` fits alone, and inserting `child` forces eviction.
    // Observe both random draws (`parent` evicted vs `child` evicted).
    let mut observed_parent_evicted = false;
    let mut observed_child_evicted = false;
    for _ in 0..256 {
        let mut storage = Storage::new(&config::Config {
            tx_cost_limit: 320_000,
            eviction_memory_time: EVICTION_MEMORY_TIME,
            ..Default::default()
        });

        assert_eq!(
            storage.insert_and_evict(parent.clone(), Vec::new(), None),
            (Ok(parent_id), HashSet::new()),
        );

        let (result, evicted) =
            storage.insert_and_evict(child.clone(), parent_outpoints.to_vec(), None);

        match result {
            Err(MempoolError::StorageEffectsTip(SameEffectsTipRejectionError::MissingOutput)) => {
                observed_parent_evicted = true;

                // Only the previously admitted `parent` is reported in `evicted`; `child` was never
                // previously admitted and its failure is reported via `Err(MissingOutput)`.
                assert_eq!(evicted, HashSet::from([parent_id]));
                assert_eq!(storage.transaction_count(), 0);
                assert_eq!(storage.total_cost(), 0);
                assert!(storage.transaction_dependencies().dependencies().is_empty());
                assert_eq!(storage.created_output(&parent_outpoints[0]), None);
                assert_eq!(storage.created_output(&child_outpoint), None);

                // `parent` (primary victim) is in 60-minute `RandomlyEvicted`, while `child`
                // (transitively evicted dependent) has a tip-scoped `MissingOutput` rejection.
                assert_eq!(
                    storage.rejection_error(&parent_id),
                    Some(SameEffectsChainRejectionError::RandomlyEvicted.into()),
                );
                assert_eq!(
                    storage.rejection_error(&child_id),
                    Some(SameEffectsTipRejectionError::MissingOutput.into()),
                );
                assert!(storage.is_rejected_same_effects(&parent_hash));
                assert!(storage.is_rejected_same_effects(&child_hash));

                // Advancing the chain tip (e.g. `parent` mined in the next block) clears `child`'s
                // tip-scoped rejection while keeping `parent` in `RandomlyEvicted`, allowing
                // `child` to enter the mempool immediately.
                storage.clear_tip_rejections();
                assert_eq!(
                    storage.rejection_error(&parent_id),
                    Some(SameEffectsChainRejectionError::RandomlyEvicted.into()),
                );
                assert_eq!(storage.rejection_error(&child_id), None);
                assert!(!storage.is_rejected_same_effects(&child_hash));
                assert_eq!(
                    storage.insert_and_evict(child.clone(), Vec::new(), None),
                    (Ok(child_id), HashSet::new()),
                );
            }
            Err(MempoolError::StorageEffectsChain(
                SameEffectsChainRejectionError::RandomlyEvicted,
            )) => {
                observed_child_evicted = true;
                assert!(evicted.is_empty());
                assert_eq!(storage.transaction_count(), 1);
                assert!(storage.contains_transaction_exact(&parent_hash));
                assert!(!storage.contains_transaction_exact(&child_hash));
            }
            other => panic!("inserting 320 KB child over 320 KB limit must fail, got {other:?}"),
        }

        if observed_parent_evicted && observed_child_evicted {
            break;
        }
    }
    assert!(
        observed_parent_evicted && observed_child_evicted,
        "expected both eviction draws in 256 trials: parent={observed_parent_evicted}, child={observed_child_evicted}"
    );

    // 2. `tx_cost_limit = 640_000`: both `parent` and `child` are previously admitted, and an
    // independent 320,000-byte transaction evicts `parent` (transitively evicting `child`).
    let unrelated = pq_tx_320k(
        [
            OutPoint {
                hash: transaction::Hash([0x55; 32]),
                index: 0,
            },
            OutPoint {
                hash: transaction::Hash([0x56; 32]),
                index: 0,
            },
        ],
        0x44,
    );
    let unrelated_id = unrelated.transaction.id;

    let mut observed_both_residents_evicted = false;
    for _ in 0..256 {
        let mut storage = Storage::new(&config::Config {
            tx_cost_limit: 640_000,
            eviction_memory_time: EVICTION_MEMORY_TIME,
            ..Default::default()
        });
        assert_eq!(
            storage.insert(parent.clone(), Vec::new(), None),
            Ok(parent_id)
        );
        assert_eq!(
            storage.insert(child.clone(), parent_outpoints.to_vec(), None),
            Ok(child_id),
        );
        assert_eq!(storage.transaction_count(), 2);

        let (result, evicted) = storage.insert_and_evict(unrelated.clone(), Vec::new(), None);
        if result == Ok(unrelated_id) && evicted.contains(&parent_id) {
            observed_both_residents_evicted = true;
            assert_eq!(evicted, HashSet::from([parent_id, child_id]));
            assert_eq!(storage.transaction_count(), 1);
            assert!(storage.contains_transaction_exact(&unrelated_id.mined_id()));
            assert_eq!(
                storage.rejection_error(&parent_id),
                Some(SameEffectsChainRejectionError::RandomlyEvicted.into()),
            );
            assert_eq!(
                storage.rejection_error(&child_id),
                Some(SameEffectsTipRejectionError::MissingOutput.into()),
            );
            break;
        }
    }
    assert!(
        observed_both_residents_evicted,
        "expected parent draw to transitively evict both previously admitted residents"
    );
}

/// Expiring a parent transaction must also return and reject its transitively removed 0-conf
/// dependents (cancelling any pending output waiters on them), and `reject_if_needed_at_tip`
/// must skip tip-scoped rejections from a stale tip or newly mined parent race while still
/// caching genuine settled-tip missing-input rejections.
#[tokio::test]
async fn mempool_expired_parent_reports_transitive_dependents_and_skips_stale_tip_rejections() {
    use zebra_chain::{block, parameters::NetworkUpgrade};
    use zebra_consensus::error::TransactionError;

    let _init_guard = zebra_test::init();

    let v7_tx = |outpoints: &[OutPoint], expiry: Height, tag: u8| -> VerifiedUnminedTx {
        let unmined: UnminedTx = Arc::new(Transaction::test_v7(
            Vec::new(),
            Vec::new(),
            outpoints
                .iter()
                .map(|&outpoint| transparent::PqInput {
                    outpoint,
                    sequence: u32::MAX,
                    unlock_script: transparent::Script::new(&[tag; 64]),
                })
                .collect(),
            vec![transparent::PqOutput::new(
                Amount::try_from(20_000).expect("valid amount"),
                bonsai_lock(tag),
            )],
            LockTime::unlocked(),
            expiry,
        ))
        .into();
        let fee = unmined.conventional_fee;
        VerifiedUnminedTx::new(unmined, fee, 0, 1, Arc::new(Vec::new()))
            .expect("test transaction pays its ZIP 317 fee")
    };

    let mut storage = Storage::new(&config::Config {
        tx_cost_limit: u64::MAX,
        eviction_memory_time: EVICTION_MEMORY_TIME,
        ..Default::default()
    });

    // 1. Transitive expiry: `parent` expires at Height(10), while `child` expires at Height(50).
    let parent = v7_tx(&[PQ_OUTPOINT], Height(10), 0x31);
    let parent_id = parent.transaction.id;
    let parent_outpoint = OutPoint::from_usize(parent_id.mined_id(), 0);
    let child = v7_tx(&[parent_outpoint], Height(50), 0x32);
    let child_id = child.transaction.id;
    let child_outpoint = OutPoint::from_usize(child_id.mined_id(), 0);

    assert_eq!(
        storage.insert(parent.clone(), Vec::new(), Some(Height(9))),
        Ok(parent_id)
    );
    assert_eq!(
        storage.insert(child.clone(), vec![parent_outpoint], Some(Height(9))),
        Ok(child_id)
    );

    let grandchild_wait = storage.pending_outputs.queue(child_outpoint);
    assert_eq!(storage.pending_outputs.len(), 1);

    let expired_removed = storage.remove_expired_transactions(Height(10));
    assert_eq!(
        expired_removed,
        HashSet::from([parent_id, child_id]),
        "remove_expired_transactions must report transitively removed dependents too",
    );
    assert_eq!(
        storage.rejection_error(&parent_id),
        Some(SameEffectsChainRejectionError::Expired.into()),
    );
    assert_eq!(
        storage.rejection_error(&child_id),
        Some(SameEffectsTipRejectionError::MissingOutput.into()),
    );
    assert_eq!(storage.pending_outputs.len(), 0);
    let wait_err = grandchild_wait
        .await
        .expect_err("cancelled waiter fails fast");
    assert_eq!(
        *wait_err.downcast::<TransactionError>().unwrap(),
        TransactionError::TransparentInputNotFound,
    );

    // 2. Stale-tip and newly-mined-parent filtering in `reject_if_needed_at_tip`.
    storage.clear();
    let tip_a = (Height(100), block::Hash([0xaa; 32]));
    let tip_b = (Height(101), block::Hash([0xbb; 32]));

    // Stale `expected_tip` must not poison `child` at `tip_b`.
    storage.reject_if_needed_at_tip(
        child_id,
        TransactionDownloadVerifyError::Invalid {
            error: TransactionError::TransparentInputNotFound,
            advertiser_addr: None,
            transaction_upgrade: Some(NetworkUpgrade::Nu8),
            verification_height: Height(101),
            expected_tip: Some(tip_a),
            enqueued_tip_hash: Some(tip_a.1),
            spent_outpoints: vec![parent_outpoint],
        },
        Some(tip_b),
        Some(tip_b.1),
    );
    assert_eq!(storage.rejection_error(&child_id), None);

    // Record `parent` as mined in `tip_b` with `parent_outpoint` left unspent.
    storage.reject_and_remove_same_effects(
        &HashSet::from([parent_id.mined_id()]),
        vec![parent.transaction.transaction.clone()],
    );
    storage.clear_tip_rejections();

    // Even if a split-read race reported `tip_b`, `child` spending only `parent_outpoint` (which
    // is unspent in `tip_b`) is not cached as rejected.
    storage.reject_if_needed_at_tip(
        child_id,
        TransactionDownloadVerifyError::Invalid {
            error: TransactionError::TransparentInputNotFound,
            advertiser_addr: None,
            transaction_upgrade: Some(NetworkUpgrade::Nu8),
            verification_height: Height(102),
            expected_tip: Some(tip_b),
            enqueued_tip_hash: Some(tip_b.1),
            spent_outpoints: vec![parent_outpoint],
        },
        Some(tip_b),
        Some(tip_b.1),
    );
    assert_eq!(storage.rejection_error(&child_id), None);

    // A settled-tip transaction that also spends a genuinely missing second input IS cached in
    // `tip_rejected_exact` so peers cannot repeatedly force re-downloads.
    let missing_second = OutPoint {
        hash: transaction::Hash([0xfe; 32]),
        index: 0,
    };
    let bogus_two_input = v7_tx(&[parent_outpoint, missing_second], Height(150), 0x33);
    let bogus_id = bogus_two_input.transaction.id;
    storage.reject_if_needed_at_tip(
        bogus_id,
        TransactionDownloadVerifyError::Invalid {
            error: TransactionError::TransparentInputNotFound,
            advertiser_addr: None,
            transaction_upgrade: Some(NetworkUpgrade::Nu8),
            verification_height: Height(102),
            expected_tip: Some(tip_b),
            enqueued_tip_hash: Some(tip_b.1),
            spent_outpoints: vec![parent_outpoint, missing_second],
        },
        Some(tip_b),
        Some(tip_b.1),
    );
    assert_eq!(
        storage.rejection_error(&bogus_id),
        Some(
            ExactTipRejectionError::FailedVerification(TransactionError::TransparentInputNotFound)
                .into()
        ),
    );
}
