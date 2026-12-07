//! Tests that the address reads ignore a non-finalized chain whose fork finalization dropped.

use std::{collections::HashSet, sync::Arc};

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

/// The address reads ignore a best chain whose fork finalization dropped during the read,
/// instead of applying its transfers over the competing finalized block.
#[test]
fn address_reads_ignore_a_dropped_fork() {
    let _init_guard = zebra_test::init();
    let DroppedFork {
        state,
        dropped,
        extending,
    } = dropped_fork();
    let db = &state.db;
    let addresses = HashSet::from([address()]);

    let balance = |chain: Option<Arc<Chain>>| {
        read::transparent_balance(chain, db, addresses.clone()).expect("the balance read succeeds")
    };
    let utxo_values = |chain: Option<Arc<Chain>>| {
        read::address_utxos(
            &Mainnet,
            chain,
            db,
            addresses.clone(),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .expect("the UTXO read succeeds")
        .utxos()
        .map(|(_address, _txid, _location, output)| output.value())
        .collect::<Vec<_>>()
    };
    let tx_id_count = |chain: Option<Arc<Chain>>| {
        read::transparent_tx_ids(
            chain,
            db,
            addresses.clone(),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .expect("the transaction ID read succeeds")
        .len()
    };

    let amount = |value| Amount::try_from(value).expect("valid amount");

    // The finalized chain pays 3 at height 1 and 7 at height 2.
    assert_eq!(balance(None), (amount(10), 10));
    assert_eq!(utxo_values(None), [amount(3), amount(7)]);
    assert_eq!(tx_id_count(None), 2);

    // A read that took the dropped fork must not add the fork's height 3 payment of 6.
    assert_eq!(balance(Some(dropped.clone())), balance(None));
    assert_eq!(utxo_values(Some(dropped.clone())), utxo_values(None));
    assert_eq!(tx_id_count(Some(dropped)), tx_id_count(None));

    // A read that took a chain extending the finalized tip still adds its payment of 11.
    assert_eq!(balance(Some(extending.clone())), (amount(21), 21));
    assert_eq!(
        utxo_values(Some(extending.clone())),
        [amount(3), amount(7), amount(11)]
    );
    assert_eq!(tx_id_count(Some(extending)), 3);
}

/// The guard keeps a chain that holds the finalized tip or starts at its child, and drops a
/// chain from another fork, wherever that chain starts.
#[test]
fn chain_extending_finalized_tip_keeps_only_chains_on_the_finalized_fork() {
    let _init_guard = zebra_test::init();
    let DroppedFork {
        state,
        dropped,
        extending,
    } = dropped_fork();
    let tip = state.db.tip();
    let (tip_height, _tip_hash) = tip.expect("the state has a tip");
    assert_eq!(tip_height, Height(2));

    let kept = |chain: &Arc<Chain>, tip| chain_extending_finalized_tip(Some(chain), tip).is_some();

    // The dropped fork overlaps the finalized tip with a different block.
    assert!(!kept(&dropped, tip));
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
    assert!(!kept(&extending, Some((Height(2), fork2_hash))));
}
