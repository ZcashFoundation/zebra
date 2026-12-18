//! Tests for ZIP-317 transaction selection for block template production

#![allow(clippy::unwrap_in_result)]

use zcash_keys::address::Address;
use zcash_transparent::address::TransparentAddress;

use zebra_chain::{
    amount::Amount,
    block::{Header, Height, MAX_BLOCK_BYTES},
    parameters::Network,
    transaction,
    transparent::OutPoint,
};
use zebra_node_services::mempool::TransactionDependencies;

use crate::methods::types::{get_block_template::MinerParams, transaction::TransactionTemplate};

use super::{max_transaction_count_size, select_mempool_transactions};

#[test]
fn excludes_tx_with_unselected_dependencies() {
    let network = Network::Mainnet;
    let mut mempool_tx_deps = TransactionDependencies::default();

    let unmined_tx = network
        .unmined_transactions_in_blocks(..)
        .next()
        .expect("should not be empty");

    mempool_tx_deps.add(
        unmined_tx.transaction.id.mined_id(),
        vec![OutPoint::from_usize(transaction::Hash([0; 32]), 0)],
    );

    assert_eq!(
        select_mempool_transactions(
            &network,
            Height(1_000_000),
            &MinerParams::from(Address::from(TransparentAddress::PublicKeyHash([0x7e; 20]))),
            vec![unmined_tx],
            mempool_tx_deps,
            None,
            None,
        ),
        Ok(vec![]),
        "should not select any transactions when dependencies are unavailable"
    );
}

#[test]
fn includes_tx_with_selected_dependencies() {
    let network = Network::Mainnet;
    let unmined_txs: Vec<_> = network.unmined_transactions_in_blocks(..).take(3).collect();

    let dependent_tx1 = unmined_txs.first().expect("should have 3 txns");
    let dependent_tx2 = unmined_txs.get(1).expect("should have 3 txns");
    let independent_tx_id = unmined_txs
        .get(2)
        .expect("should have 3 txns")
        .transaction
        .id
        .mined_id();

    let mut mempool_tx_deps = TransactionDependencies::default();
    mempool_tx_deps.add(
        dependent_tx1.transaction.id.mined_id(),
        vec![OutPoint::from_usize(independent_tx_id, 0)],
    );
    mempool_tx_deps.add(
        dependent_tx2.transaction.id.mined_id(),
        vec![
            OutPoint::from_usize(independent_tx_id, 0),
            OutPoint::from_usize(transaction::Hash([0; 32]), 0),
        ],
    );

    let selected_txs = select_mempool_transactions(
        &network,
        Height(1_000_000),
        &MinerParams::from(Address::from(TransparentAddress::PublicKeyHash([0x7e; 20]))),
        unmined_txs.clone(),
        mempool_tx_deps.clone(),
        None,
        None,
    )
    .unwrap();

    assert_eq!(
        selected_txs.len(),
        2,
        "should select the independent transaction and 1 of the dependent txs, selected: {selected_txs:?}"
    );

    let selected_tx_by_id = |id| {
        selected_txs
            .iter()
            .find(|(_, tx)| tx.transaction.id.mined_id() == id)
    };

    let (dependency_depth, _) =
        selected_tx_by_id(independent_tx_id).expect("should select the independent tx");

    assert_eq!(
        *dependency_depth, 0,
        "should return a dependency depth of 0 for the independent tx"
    );

    let (dependency_depth, _) = selected_tx_by_id(dependent_tx1.transaction.id.mined_id())
        .expect("should select dependent_tx1");

    assert_eq!(
        *dependency_depth, 1,
        "should return a dependency depth of 1 for the dependent tx"
    );
}

/// Checks that transaction selection reserves space for the block header and the transaction
/// count, which [`MAX_BLOCK_BYTES`] covers: a transaction exactly filling the remaining safe
/// budget is selected, and a transaction one byte larger is not (GHSA-95m2-vx53-v2jw).
#[test]
fn reserves_space_for_block_header_and_transaction_count() {
    let network = Network::Mainnet;
    let height = Height(1_000_000);
    let miner_params =
        MinerParams::from(Address::from(TransparentAddress::PublicKeyHash([0x7e; 20])));

    let coinbase_tx_size =
        TransactionTemplate::new_coinbase(&network, height, &miner_params, Amount::zero())
            .expect("valid coinbase transaction template")
            .data
            .as_ref()
            .len();

    let safe_budget = usize::try_from(MAX_BLOCK_BYTES).expect("fits in memory")
        - Header::serialized_size(&network)
        - max_transaction_count_size()
        - coinbase_tx_size;

    let mut unmined_tx = network
        .unmined_transactions_in_blocks(..)
        .next()
        .expect("should not be empty");

    unmined_tx.transaction.size = safe_budget;

    assert_eq!(
        select_mempool_transactions(
            &network,
            height,
            &miner_params,
            vec![unmined_tx.clone()],
            TransactionDependencies::default(),
            None,
            None,
        )
        .unwrap()
        .len(),
        1,
        "should select a transaction exactly filling the safe block budget"
    );

    unmined_tx.transaction.size = safe_budget + 1;

    assert_eq!(
        select_mempool_transactions(
            &network,
            height,
            &miner_params,
            vec![unmined_tx],
            TransactionDependencies::default(),
            None,
            None,
        ),
        Ok(vec![]),
        "should not select a transaction one byte over the safe block budget"
    );
}

/// Orchard and Ironwood candidates must share the ZIP-218 budget with the Sapling coinbase.
#[test]
fn reserves_shielded_budget_for_sapling_coinbase() {
    use super::super::CoinbaseCache;
    use crate::config::mining::{default_miner_address, MinerAddressType};
    use std::sync::Arc;
    use zebra_chain::{
        parameters::{testnet::ConfiguredActivationHeights, NetworkUpgrade},
        serialization::{ZcashDeserializeInto, ZcashSerialize},
        transaction::{
            arbitrary::{fake_bundle_for_branch, fake_v6_transaction},
            Transaction, VerifiedUnminedTx,
        },
    };
    use zebra_consensus::ShieldedActionCounts;

    let _init_guard = zebra_test::init();
    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            canopy: Some(1),
            nu5: Some(2),
            nu6: Some(3),
            nu6_1: Some(4),
            nu6_2: Some(5),
            nu6_3: Some(6),
            nu7: Some(1_000),
            ..Default::default()
        }
        .into(),
    );
    let height = Height(1_000);
    let miner = MinerParams::from(
        Address::decode(
            &network,
            default_miner_address(network.kind(), &MinerAddressType::Sapling),
        )
        .unwrap(),
    );
    let cache = CoinbaseCache::default();
    let sizing = TransactionTemplate::new_coinbase_with_parent_pools(
        &network,
        height,
        &miner,
        Amount::zero(),
        Some(Amount::zero()),
    )
    .unwrap();
    let sizing_tx: Transaction = sizing.data.as_ref().zcash_deserialize_into().unwrap();
    let coinbase_counts = ShieldedActionCounts::from_transaction(&sizing_tx);
    assert!(sizing_tx.sapling_outputs().count() > 0);
    cache.store(height, Amount::zero(), Some(Amount::zero()), sizing);

    let transaction = fake_v6_transaction(
        NetworkUpgrade::Nu7,
        Some(
            fake_bundle_for_branch(
                zcash_protocol::consensus::BranchId::Nu7,
                orchard::ValuePool::Orchard,
                2,
                1,
            )
            .expect("NU7 supports Orchard"),
        ),
        Some(
            fake_bundle_for_branch(
                zcash_protocol::consensus::BranchId::Nu7,
                orchard::ValuePool::Ironwood,
                2,
                2,
            )
            .expect("NU7 supports Ironwood"),
        ),
    );
    // Distinct serialized transactions ensure the selector's txid map keeps all candidates.
    let candidates: Vec<_> = (0..83)
        .map(|i| {
            let mut tx = transaction.clone();
            tx.set_expiry_height(Height(2_000 + i));
            let tx = zebra_chain::transaction::UnminedTx::from(Arc::new(tx));
            let fee = tx.conventional_fee;
            VerifiedUnminedTx::new(tx, fee, 0, 0, Arc::new(vec![])).unwrap()
        })
        .collect();
    let extra_counts =
        ShieldedActionCounts::from_transaction(&candidates[0].transaction.transaction);
    let selected = select_mempool_transactions(
        &network,
        height,
        &miner,
        candidates,
        TransactionDependencies::default(),
        Some(&cache),
        Some(Amount::zero()),
    )
    .unwrap();
    assert_eq!(
        selected.len(),
        (330 - coinbase_counts.shielded_cost()) / 4,
        "each candidate spends four units of the budget reserved after the coinbase",
    );
    let counts = selected.iter().fold(coinbase_counts, |counts, (_, tx)| {
        counts.saturating_add(ShieldedActionCounts::from_transaction(
            &tx.transaction.transaction,
        ))
    });
    assert!(counts.exceeded_limit().is_none());
    assert!(counts
        .saturating_add(extra_counts)
        .exceeded_limit()
        .is_some());

    let fees = selected
        .iter()
        .map(|(_, tx)| tx.miner_fee)
        .sum::<zebra_chain::amount::Result<Amount<_>>>()
        .unwrap();
    let actual = TransactionTemplate::new_coinbase_with_parent_pools(
        &network,
        height,
        &miner,
        fees,
        Some(Amount::zero()),
    )
    .unwrap();
    let actual_tx: Transaction = actual.data.as_ref().zcash_deserialize_into().unwrap();
    assert_eq!(
        ShieldedActionCounts::from_transaction(&actual_tx),
        coinbase_counts
    );
    assert_eq!(
        actual.data.as_ref().len(),
        sizing_tx.zcash_serialized_size()
    );
}

/// The fees of a block add at most `V7_COINBASE_FEE_BYTES` to its V7 coinbase, and transaction
/// selection leaves exactly that much space for them, or none before V7.
#[test]
fn reserves_space_for_the_fees_of_a_v7_coinbase() {
    use super::{super::CoinbaseCache, V7_COINBASE_FEE_BYTES};
    use crate::config::mining::{default_miner_address, MinerAddressType};
    use zebra_chain::parameters::{
        subsidy::{nsm_reissuance_is_active, scheduled_block_subsidy},
        testnet::ConfiguredActivationHeights,
    };

    let _init_guard = zebra_test::init();
    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            nu7: Some(1),
            nu8: Some(2),
            ..Default::default()
        }
        .into(),
    );
    // The scheduled block subsidy is zero from some height. The search steps by 1,000 blocks.
    let no_subsidy = (1..)
        .map(|thousands| Height(thousands * 1_000))
        .find(|height| scheduled_block_subsidy(*height, &network) == Ok(Amount::zero()))
        .expect("the block subsidy halves until it is zero");

    let transparent =
        MinerParams::from(Address::from(TransparentAddress::PublicKeyHash([0x7e; 20])));
    let unified = default_miner_address(network.kind(), &MinerAddressType::Unified);
    let ironwood = MinerParams::from(Address::decode(&network, unified).unwrap());

    let mut unmined_tx = Network::Mainnet
        .unmined_transactions_in_blocks(..)
        .next()
        .expect("should not be empty");
    let fees = unmined_tx.miner_fee;
    assert!(fees.zatoshis() > 1);

    // Each height and miner, and the bytes that the fees add to the coinbase.
    for (height, miner, fee_bytes) in [
        (Height(1), &transparent, 0),
        (Height(2), &transparent, 10),
        (no_subsidy, &transparent, V7_COINBASE_FEE_BYTES),
        (no_subsidy, &ironwood, V7_COINBASE_FEE_BYTES),
    ] {
        let parent_nsm_value_balance =
            nsm_reissuance_is_active(height, &network).then(Amount::zero);
        let coinbase = |fees| {
            TransactionTemplate::new_coinbase_with_parent_pools(
                &network,
                height,
                miner,
                fees,
                parent_nsm_value_balance,
            )
            .expect("valid coinbase transaction template")
        };
        let sizing = coinbase(Amount::zero());
        let sizing_size = sizing.data.as_ref().len();
        let with_fees_size = coinbase(fees).data.as_ref().len();
        assert_eq!(with_fees_size - sizing_size, fee_bytes, "{height:?}");

        // Transaction selection takes the sizing coinbase from the cache.
        let cache = CoinbaseCache::default();
        cache.store(height, Amount::zero(), parent_nsm_value_balance, sizing);

        let safe_budget = usize::try_from(MAX_BLOCK_BYTES).expect("fits in memory")
            - Header::serialized_size(&network)
            - max_transaction_count_size()
            - sizing_size
            - if height < Height(2) {
                0
            } else {
                V7_COINBASE_FEE_BYTES
            };
        let mut selected = |size| {
            unmined_tx.transaction.size = size;

            select_mempool_transactions(
                &network,
                height,
                miner,
                vec![unmined_tx.clone()],
                TransactionDependencies::default(),
                Some(&cache),
                parent_nsm_value_balance,
            )
            .expect("the sizing coinbase is cached")
            .len()
        };
        assert_eq!(selected(safe_budget), 1, "{height:?}");
        assert_eq!(selected(safe_budget + 1), 0, "{height:?}");
    }
}

/// Transaction selection leaves out the transactions in a frozen pool, the transactions that
/// create a note in a pool that is closed to note creation, and the transactions that depend on
/// them.
#[test]
fn excludes_txs_in_frozen_pools() {
    use zebra_chain::{
        parameters::ShieldedPoolFreezes,
        shielded_pool::ShieldedPool::{self, Orchard, Sapling},
    };

    let _init_guard = zebra_test::init();
    let network = Network::Mainnet;
    let height = Height(1_000_000);
    let unmined_txs: Vec<_> = network.unmined_transactions_in_blocks(..).collect();
    // A Sapling output puts a transaction in the Sapling pool, and creates a note in it. So do
    // Orchard actions with outputs enabled in the Orchard pool.
    let creates_note_in = |pool: ShieldedPool, tx: &zebra_chain::transaction::VerifiedUnminedTx| {
        let tx = &tx.transaction.transaction;
        let creates_note = match pool {
            Sapling => tx.sapling_outputs().next().is_some(),
            Orchard => tx
                .orchard_flags()
                .is_some_and(|flags| flags.outputs_enabled()),
            pool => unreachable!("the test doesn't cover the {pool} pool"),
        };
        tx.uses_shielded_pool(pool) && creates_note
    };

    for pool in [Sapling, Orchard] {
        let pool_tx = unmined_txs
            .iter()
            .find(|tx| creates_note_in(pool, tx))
            .expect("the test blocks have a transaction that creates a note in the pool")
            .clone();
        let mut other_txs = unmined_txs
            .iter()
            .filter(|tx| !tx.transaction.transaction.uses_shielded_pool(pool));
        let independent_tx = other_txs
            .next()
            .expect("the test blocks have transactions")
            .clone();
        let dependent_tx = other_txs
            .next()
            .expect("the test blocks have transactions")
            .clone();

        let mut mempool_tx_deps = TransactionDependencies::default();
        mempool_tx_deps.add(
            dependent_tx.transaction.id.mined_id(),
            vec![OutPoint::from_usize(pool_tx.transaction.id.mined_id(), 0)],
        );

        let select = |freezes| {
            let mut miner_params =
                MinerParams::from(Address::from(TransparentAddress::PublicKeyHash([0x7e; 20])));
            miner_params.shielded_pool_freezes = freezes;
            let selected = select_mempool_transactions(
                &network,
                height,
                &miner_params,
                vec![
                    pool_tx.clone(),
                    independent_tx.clone(),
                    dependent_tx.clone(),
                ],
                mempool_tx_deps.clone(),
                None,
                None,
            )
            .expect("the transparent coinbase is valid");
            let mut ids: Vec<_> = selected
                .iter()
                .map(|(_, tx)| tx.transaction.id.mined_id())
                .collect();
            ids.sort();
            ids
        };
        let ids = |txs: &[&zebra_chain::transaction::VerifiedUnminedTx]| {
            let mut ids: Vec<_> = txs.iter().map(|tx| tx.transaction.id.mined_id()).collect();
            ids.sort();
            ids
        };

        let frozen_from =
            |height| ShieldedPoolFreezes::default().with_configured_height(pool, height);
        let closed_from = |height| {
            ShieldedPoolFreezes::default().with_unchecked_note_creation_closure_height(pool, height)
        };
        let rules: [&dyn Fn(Height) -> ShieldedPoolFreezes; 2] = [&frozen_from, &closed_from];
        for rules_from in rules {
            assert_eq!(
                select(rules_from(height)),
                ids(&[&independent_tx]),
                "{pool}"
            );
            assert_eq!(
                select(rules_from(Height(height.0 + 1))),
                ids(&[&pool_tx, &independent_tx, &dependent_tx]),
                "{pool}"
            );
        }
    }
}
