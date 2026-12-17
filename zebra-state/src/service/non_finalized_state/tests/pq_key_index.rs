//! The post-quantum (PQ) key index of non-finalized blocks: receives, spends, a coin created
//! and spent in one block, and reorgs that remove either block.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use zebra_chain::{
    amount::{Amount, NegativeAllowed},
    block::Height,
    transaction, transparent,
};

use crate::{
    service::non_finalized_state::Chain,
    tests::setup::{legacy_input, pq_input, v7_transaction},
    OutputLocation, TransactionLocation,
};

use super::pq_coins::{
    child_with, contextual, fixtures, legacy_output, transfer_pq_output, TRANSFER_VALUE,
};

type UtxoChanges = (
    BTreeMap<OutputLocation, transparent::PqOutput>,
    BTreeSet<OutputLocation>,
);

fn keys() -> HashSet<transparent::PqLock> {
    HashSet::from([transfer_pq_output().lock])
}

/// Returns the PQ coins that `chain` creates for [`keys`] and doesn't spend, and the PQ coins
/// of [`keys`] that it spends.
fn utxo_changes(chain: &Chain) -> UtxoChanges {
    chain.partial_pq_utxo_changes(&keys(), &(Height(0)..=Height::MAX), None)
}

fn tx_ids(chain: &Chain) -> BTreeMap<TransactionLocation, transaction::Hash> {
    chain.partial_pq_tx_ids(&keys(), Height(0)..=Height::MAX, None)
}

fn balance_change(chain: &Chain, from: Height) -> (Amount<NegativeAllowed>, u64) {
    chain.partial_pq_balance_change_from(&keys(), from)
}

/// Returns `zatoshis` as a balance change.
fn change(zatoshis: i64) -> Amount<NegativeAllowed> {
    Amount::try_from(zatoshis).expect("valid amount")
}

#[test]
fn pq_key_index_tracks_receives_spends_and_reorgs() {
    let _init_guard = zebra_test::init();

    let (finalized, before, parent, legacy_coin) = fixtures();
    let height = parent
        .coinbase_height()
        .and_then(|height| height.next().ok())
        .expect("the parent has a height");

    // Block A receives a PQ coin. It has no legacy outputs, so the coin is output 0.
    let block_a = child_with(
        &parent,
        vec![v7_transaction(
            vec![legacy_input(legacy_coin)],
            Vec::new(),
            Vec::new(),
            vec![transfer_pq_output()],
        )],
    );
    let contextual_a = contextual(block_a.clone(), &before, &finalized).expect("valid spend");
    let receive_txid = contextual_a.transaction_hashes[1];
    let pq_coin = transparent::OutPoint {
        hash: receive_txid,
        index: 0,
    };
    let after_a = before
        .clone()
        .push(contextual_a)
        .expect("block A extends the chain");

    // The block indexes the PQ coin under its key. The address of the spent legacy coin gets
    // no created coin.
    let block_a_transfers = &after_a.transparent_transfers_by_height[&height];
    let key_transfers = block_a_transfers
        .get_pq_key(&transfer_pq_output().lock)
        .expect("block A changes the key");
    let coin_location = OutputLocation::from_usize(height, 1, 0);
    assert_eq!(
        key_transfers
            .created()
            .iter()
            .map(|(location, _utxo)| *location)
            .collect::<Vec<_>>(),
        [coin_location],
    );
    let address = legacy_output(1)
        .address(&zebra_chain::parameters::Network::Mainnet)
        .expect("the legacy coin pays an address");
    let address_transfers = block_a_transfers
        .get(&address)
        .expect("block A spends from the address");
    assert!(address_transfers.created().is_empty());

    // Block B spends the PQ coin into a legacy output.
    let next_height = height.next().expect("the height is valid");
    let block_b = child_with(
        &block_a,
        vec![v7_transaction(
            Vec::new(),
            vec![legacy_output(2)],
            vec![pq_input(pq_coin)],
            Vec::new(),
        )],
    );
    let contextual_b = contextual(block_b, &after_a, &finalized).expect("valid spend");
    let spend_txid = contextual_b.transaction_hashes[1];
    let after_b = after_a
        .clone()
        .push(contextual_b)
        .expect("block B extends the chain");

    let receive_location = TransactionLocation::from_usize(height, 1);
    let spend_location = TransactionLocation::from_usize(next_height, 1);

    assert_eq!(utxo_changes(&before), UtxoChanges::default());
    assert_eq!(tx_ids(&before), BTreeMap::new());

    assert_eq!(
        utxo_changes(&after_a),
        (
            [(coin_location, transfer_pq_output())].into(),
            BTreeSet::new()
        ),
    );
    assert_eq!(tx_ids(&after_a), [(receive_location, receive_txid)].into());
    assert_eq!(
        balance_change(&after_a, Height(0)),
        (change(TRANSFER_VALUE), TRANSFER_VALUE.unsigned_abs()),
    );

    // The chain leaves out the coins it creates and then spends.
    assert_eq!(
        utxo_changes(&after_b),
        (BTreeMap::new(), [coin_location].into()),
    );
    assert_eq!(after_b.partial_pq_spent_utxo_count(&keys()), 1);
    assert_eq!(
        tx_ids(&after_b),
        [
            (receive_location, receive_txid),
            (spend_location, spend_txid)
        ]
        .into(),
    );
    assert_eq!(
        balance_change(&after_b, Height(0)),
        (change(0), TRANSFER_VALUE.unsigned_abs()),
    );
    assert_eq!(
        balance_change(&after_b, next_height),
        (change(-TRANSFER_VALUE), 0),
        "the balance change starts at the requested height",
    );

    // A reorg that removes the spend keeps the receive.
    let without_spend = after_b
        .fork(block_a.hash())
        .expect("block A is in the chain");
    assert_eq!(utxo_changes(&without_spend), utxo_changes(&after_a));
    assert_eq!(tx_ids(&without_spend), tx_ids(&after_a));
    assert_eq!(
        balance_change(&without_spend, Height(0)),
        balance_change(&after_a, Height(0)),
    );

    // A reorg that removes the receive removes both.
    let without_receive = after_b
        .fork(parent.hash())
        .expect("the parent is in the chain");
    assert_eq!(utxo_changes(&without_receive), UtxoChanges::default());
    assert_eq!(tx_ids(&without_receive), BTreeMap::new());
    assert_eq!(balance_change(&without_receive, Height(0)), (change(0), 0));
}

#[test]
fn pq_key_index_tracks_a_coin_created_and_spent_in_one_block() {
    let _init_guard = zebra_test::init();

    let (finalized, before, parent, legacy_coin) = fixtures();
    let height = parent
        .coinbase_height()
        .and_then(|height| height.next().ok())
        .expect("the parent has a height");

    // The receive has one legacy output before its PQ output, so the coin is output 1.
    let zero_change = transparent::Output::new(Amount::zero(), legacy_output(4).lock_script);
    let receive = v7_transaction(
        vec![legacy_input(legacy_coin)],
        vec![zero_change],
        Vec::new(),
        vec![transfer_pq_output()],
    );
    let pq_coin = transparent::OutPoint {
        hash: receive.hash(),
        index: 1,
    };
    let spend = v7_transaction(
        Vec::new(),
        vec![legacy_output(5)],
        vec![pq_input(pq_coin)],
        Vec::new(),
    );
    let block = child_with(&parent, vec![receive, spend]);
    let contextual = contextual(block, &before, &finalized).expect("valid spends");
    let (receive_txid, spend_txid) = (
        contextual.transaction_hashes[1],
        contextual.transaction_hashes[2],
    );
    let after = before
        .push(contextual)
        .expect("the block extends the chain");

    let coin_location = OutputLocation::from_usize(height, 1, 1);
    assert_eq!(
        utxo_changes(&after),
        (BTreeMap::new(), [coin_location].into()),
        "the block creates and spends the coin",
    );
    assert_eq!(
        tx_ids(&after),
        [
            (TransactionLocation::from_usize(height, 1), receive_txid),
            (TransactionLocation::from_usize(height, 2), spend_txid),
        ]
        .into(),
    );
    assert_eq!(
        balance_change(&after, Height(0)),
        (change(0), TRANSFER_VALUE.unsigned_abs()),
    );
}
