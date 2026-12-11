//! Tests that the address reads retry a non-finalized chain whose fork finalization dropped.

use std::{cell::Cell, collections::HashSet, sync::Arc};

use zebra_chain::{
    amount::Amount,
    block::{Block, Height},
    parameters::Network::{self, Mainnet},
    serialization::ZcashDeserializeInto,
    transaction::Transaction,
    transparent::{self, Output},
    value_balance::ValueBalance,
};

use crate::{
    arbitrary::Prepare,
    service::{
        finalized_state::FinalizedState,
        non_finalized_state::Chain,
        read::{self, address::utxo::ADDRESS_HEIGHTS_FULL_RANGE, chain_extending_finalized_tip},
    },
    tests::FakeChainHelper,
    CheckpointVerifiedBlock, Config,
};

/// The P2PKH address that every coinbase in these tests pays.
fn address() -> transparent::Address {
    transparent::Address::from_pub_key_hash(Mainnet.kind(), [7; 20])
}

fn pays(value: i64) -> Vec<Output> {
    vec![Output::new(
        Amount::try_from(value).expect("valid amount"),
        address().script(),
    )]
}

/// Returns `block` with its coinbase outputs replaced by `outputs`.
fn with_coinbase_outputs(block: Arc<Block>, outputs: Vec<Output>) -> Arc<Block> {
    let mut block = Block::clone(&block);
    let coinbase = Transaction::clone(&block.transactions[0]).with_transparent_outputs(outputs);
    block.transactions[0] = Arc::new(coinbase);
    Arc::new(block)
}

fn chain_above(network: &Network, finalized_tip: Height, blocks: &[Arc<Block>]) -> Arc<Chain> {
    let mut chain = Chain::new(
        network,
        finalized_tip,
        Default::default(),
        Default::default(),
        ValueBalance::fake_populated_pool(),
    );
    for block in blocks {
        chain = chain
            .push(block.clone().prepare().test_with_zero_spent_utxos())
            .expect("the test block extends the chain");
    }
    Arc::new(chain)
}

/// A finalized state whose tip is a height 2 block, a best chain that a read took before
/// finalization committed that block and dropped the chain's fork, and a chain that extends the
/// finalized tip.
struct DroppedFork {
    state: FinalizedState,
    /// Heights 2 and 3 of the dropped fork, which pay [`address`] 5 and 6 zatoshis.
    dropped: Arc<Chain>,
    /// Height 3 on top of the finalized height 2, which pays [`address`] 11 zatoshis.
    extending: Arc<Chain>,
}

fn dropped_fork() -> DroppedFork {
    let genesis = zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES
        .zcash_deserialize_into::<Arc<Block>>()
        .expect("block should deserialize");

    let mut state = FinalizedState::new_with_debug(&Config::ephemeral(), &Mainnet, true, false)
        .expect("opening an ephemeral database should succeed");
    let mut commit = |block: &Arc<Block>| {
        state
            .commit_finalized_direct(
                CheckpointVerifiedBlock::from(block.clone()).into(),
                None,
                "test",
            )
            .expect("fake block should commit");
    };

    let height1 = with_coinbase_outputs(genesis.make_fake_child(), pays(3));
    // A fake block's hash covers only its header, so the forks get different work to get
    // different hashes.
    let fork2 = with_coinbase_outputs(height1.make_fake_child().set_work(1), pays(5));
    let fork3 = with_coinbase_outputs(fork2.make_fake_child(), pays(6));
    let winner2 = with_coinbase_outputs(height1.make_fake_child().set_work(2), pays(7));
    let winner3 = with_coinbase_outputs(winner2.make_fake_child(), pays(11));
    assert_ne!(fork2.hash(), winner2.hash(), "the forks differ at height 2");

    commit(&genesis);
    commit(&height1);
    commit(&winner2);

    DroppedFork {
        dropped: chain_above(&Mainnet, Height(1), &[fork2, fork3]),
        extending: chain_above(&Mainnet, Height(2), &[winner3]),
        state,
    }
}

/// Returns a `latest_chain` closure for the address reads, which returns each of `chains` in
/// turn, then the last one again, and counts its calls in `calls`.
fn snapshots<'a>(
    chains: &'a [Option<Arc<Chain>>],
    calls: &'a Cell<usize>,
) -> impl FnMut() -> Option<Arc<Chain>> + 'a {
    move || {
        let call = calls.get();
        calls.set(call + 1);
        chains[call.min(chains.len() - 1)].clone()
    }
}

/// The address reads take a new best chain snapshot when finalization dropped the fork of the
/// one they took, instead of applying its transfers over the competing finalized block, or
/// leaving out the new best chain.
#[test]
fn address_reads_retry_a_dropped_fork_with_a_new_snapshot() {
    let _init_guard = zebra_test::init();
    let DroppedFork {
        state,
        dropped,
        extending,
    } = dropped_fork();
    let db = &state.db;
    let addresses = HashSet::from([address()]);

    // Each read returns its result, or its error message, and the number of snapshots it took.
    let balance = |chains: &[Option<Arc<Chain>>]| {
        let calls = Cell::new(0);
        let balance = read::transparent_balance(snapshots(chains, &calls), db, addresses.clone())
            .map(|(balance, _tip)| balance);
        (balance.map_err(|error| error.to_string()), calls.get())
    };
    let utxo_values = |chains: &[Option<Arc<Chain>>]| {
        let calls = Cell::new(0);
        let utxos = read::address_utxos(
            &Mainnet,
            snapshots(chains, &calls),
            db,
            addresses.clone(),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .map(|utxos| {
            utxos
                .utxos()
                .map(|(_address, _txid, _location, output)| output.value())
                .collect::<Vec<_>>()
        });
        (utxos.map_err(|error| error.to_string()), calls.get())
    };
    let tx_ids = |chains: &[Option<Arc<Chain>>]| {
        let calls = Cell::new(0);
        let tx_ids = read::transparent_tx_ids(
            snapshots(chains, &calls),
            db,
            addresses.clone(),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .map(|(tx_ids, _tip)| tx_ids.into_values().collect::<Vec<_>>());
        (tx_ids.map_err(|error| error.to_string()), calls.get())
    };

    let amount = |value| Amount::try_from(value).expect("valid amount");
    let finalized_tx_ids = tx_ids(&[None])
        .0
        .expect("the finalized state has no conflicts");
    let winner3_tx_id = extending
        .block(Height(3).into())
        .expect("the extending chain has a height 3")
        .block
        .transactions[0]
        .hash();

    // The finalized chain pays 3 at height 1 and 7 at height 2.
    assert_eq!(balance(&[None]).0.ok(), Some((amount(10), 10)));
    assert_eq!(
        utxo_values(&[None]).0.ok(),
        Some(vec![amount(3), amount(7)])
    );
    assert_eq!(finalized_tx_ids.len(), 2);

    // A chain extending the finalized tip adds its payment of 11 from one snapshot.
    let extended_tx_ids = [finalized_tx_ids.clone(), vec![winner3_tx_id]].concat();
    let extending_reads = [Some(extending.clone())];
    assert_eq!(balance(&extending_reads), (Ok((amount(21), 21)), 1));
    assert_eq!(
        utxo_values(&extending_reads),
        (Ok(vec![amount(3), amount(7), amount(11)]), 1)
    );
    assert_eq!(tx_ids(&extending_reads), (Ok(extended_tx_ids.clone()), 1));

    // A read that took the dropped fork takes a new snapshot, which extends the finalized tip,
    // instead of adding the fork's payments of 5 and 6.
    let retried_reads = [Some(dropped.clone()), Some(extending)];
    assert_eq!(balance(&retried_reads), (Ok((amount(21), 21)), 2));
    assert_eq!(
        utxo_values(&retried_reads),
        (Ok(vec![amount(3), amount(7), amount(11)]), 2)
    );
    assert_eq!(tx_ids(&retried_reads), (Ok(extended_tx_ids), 2));

    // If every snapshot is on the dropped fork, the reads fail after their retries.
    let attempts = read::FINALIZED_STATE_QUERY_RETRIES + 1;
    let dropped_reads = [Some(dropped)];
    let (balance_result, balance_calls) = balance(&dropped_reads);
    let (utxo_result, utxo_calls) = utxo_values(&dropped_reads);
    let (tx_id_result, tx_id_calls) = tx_ids(&dropped_reads);
    for (result, calls) in [
        (balance_result.map(|_| ()), balance_calls),
        (utxo_result.map(|_| ()), utxo_calls),
        (tx_id_result.map(|_| ()), tx_id_calls),
    ] {
        let error = result.expect_err("every snapshot is on the dropped fork");
        assert!(
            error.contains("fork that finalization dropped"),
            "unexpected error: {error}"
        );
        assert_eq!(calls, attempts);
    }
}

/// The guard keeps a chain that holds the finalized tip or starts at its child, ignores a chain
/// with no blocks above the tip, and rejects a chain from another fork that has blocks above it.
#[test]
fn chain_extending_finalized_tip_keeps_only_chains_on_the_finalized_fork() {
    let _init_guard = zebra_test::init();
    let DroppedFork {
        state,
        dropped,
        extending,
    } = dropped_fork();
    let tip = state.db.tip();
    let (tip_height, tip_hash) = tip.expect("the state has a tip");
    assert_eq!(tip_height, Height(2));

    let guard = |chain: &Arc<Chain>, tip| {
        chain_extending_finalized_tip(Some(chain), tip).map(|chain| chain.is_some())
    };
    let kept = |chain, tip| matches!(guard(chain, tip), Ok(true));
    let ignored = |chain, tip| matches!(guard(chain, tip), Ok(false));
    let rejected = |chain, tip| guard(chain, tip).is_err();

    // The dropped fork overlaps the finalized tip with a different block.
    assert!(rejected(&dropped, tip));
    // The extending chain starts at a child of the finalized tip.
    assert!(kept(&extending, tip));
    // An empty finalized state keeps every chain.
    assert!(kept(&dropped, None));

    // The dropped fork holds its own height 2, so it extends a tip at that block.
    let fork2_hash = dropped
        .hash_by_height(Height(2))
        .expect("the fork has a height 2");
    assert!(kept(&dropped, Some((Height(2), fork2_hash))));
    // The extending chain does not start at a child of the dropped fork's height 2.
    assert!(rejected(&extending, Some((Height(2), fork2_hash))));

    // A chain from another fork that ends at or below the finalized tip has no changes above
    // it, so a read can ignore it without a new snapshot.
    assert!(ignored(&dropped, Some((Height(3), tip_hash))));
    assert!(ignored(&dropped, Some((Height(4), tip_hash))));
    // A chain that has no block at the tip ends below it.
    assert!(ignored(&extending, Some((Height(4), tip_hash))));
}
