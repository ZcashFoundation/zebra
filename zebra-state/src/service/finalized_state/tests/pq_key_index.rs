//! The post-quantum (PQ) key index: block writes, finalized reads, reads merged with the best
//! non-finalized chain, and location rows shared with the address index. A fixed scenario
//! connects two forks, finalizes one, and reopens the database.
//!
//! The blocks are Mainnet blocks at low heights. The checkpoint path skips transaction
//! verification, and the non-finalized tests check spends without it, so V7 transactions can
//! hold PQ entries that the verifiers still refuse.

use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap, HashSet},
    rc::Rc,
    sync::Arc,
};

use zebra_chain::{
    amount::{Amount, DeferredPoolBalanceChange, NonNegative, COIN, MAX_MONEY},
    block::{self, Block, Height},
    parallel::tree::NoteCommitmentTrees,
    parameters::{testnet::ConfiguredActivationHeights, Network},
    transaction::{self, Transaction},
    transparent::{self, OutPoint, Output},
    value_balance::ValueBalance,
};

use crate::{
    arbitrary::Prepare,
    service::{
        check,
        finalized_state::{
            disk_format::{
                transparent::{AddressBalanceLocation, AddressUnspentOutput},
                IntoDisk, RawBytes,
            },
            zebra_db::transparent::BALANCE_BY_PQ_KEY,
            FinalizedState, ReadDisk, ZebraDb,
        },
        non_finalized_state::{Chain, NonFinalizedState},
        read::{self, address::utxo::ADDRESS_HEIGHTS_FULL_RANGE},
    },
    tests::setup::{legacy_input, pq_input, pq_lock, v7_transaction},
    Config, ContextuallyVerifiedBlock, OutputLocation, TransactionLocation,
};

use super::pq_coins::{address, amount, child_block, coinbase_tx, commit, genesis, outpoint};

/// The column families that hold the PQ key index. The PQ key index shares the location
/// column families with the address index.
const PQ_KEY_INDEX_COLUMN_FAMILIES: [&str; 3] = [
    BALANCE_BY_PQ_KEY,
    "tx_loc_by_transparent_addr_loc",
    "utxo_loc_by_transparent_addr_loc",
];

/// Returns a PQ output of `zatoshis` locked to `key`.
fn pq_output(zatoshis: i64, key: transparent::PqLock) -> transparent::PqOutput {
    transparent::PqOutput::new(amount(zatoshis), key)
}

/// Returns a legacy output of `zatoshis` that pays [`address`].
fn legacy_output(zatoshis: i64) -> Output {
    Output::new(amount(zatoshis), address().script())
}

/// Returns a V7 transaction that spends `legacy_inputs` and `pq_inputs`, and creates
/// `legacy_outputs` then `pq_outputs`.
fn v7_tx(
    legacy_inputs: &[OutPoint],
    legacy_outputs: Vec<Output>,
    pq_inputs: &[OutPoint],
    pq_outputs: Vec<transparent::PqOutput>,
) -> Arc<Transaction> {
    Arc::new(v7_transaction(
        legacy_inputs.iter().copied().map(legacy_input).collect(),
        legacy_outputs,
        pq_inputs.iter().copied().map(pq_input).collect(),
        pq_outputs,
    ))
}

/// Returns a V7 coinbase at `height` that pays `legacy_zatoshis` to [`address`], then
/// `pq_outputs`.
fn v7_coinbase(
    height: Height,
    legacy_zatoshis: i64,
    pq_outputs: Vec<transparent::PqOutput>,
) -> Arc<Transaction> {
    // A V7 coinbase transaction states its height in its coinbase bundle.
    let nu8_network = Network::new_regtest(
        ConfiguredActivationHeights {
            nu8: Some(1),
            ..Default::default()
        }
        .into(),
    );
    Arc::new(
        Transaction::test_v7_coinbase_with_pq_outputs(
            &nu8_network,
            height,
            vec![legacy_output(legacy_zatoshis)],
            pq_outputs,
        )
        .expect("a coinbase transaction with PQ outputs builds"),
    )
}

/// Returns `block` with its time moved `seconds` later, so it gets a hash of its own.
///
/// [`child_block`] copies the parent's header, so two children of one parent have the same hash
/// unless their headers differ.
fn later(block: Arc<Block>, seconds: i64) -> Arc<Block> {
    let mut block = Block::clone(&block);
    block.header = Arc::new(block::Header {
        time: block.header.time + chrono::Duration::seconds(seconds),
        ..*block.header
    });
    Arc::new(block)
}

fn location(height: u32, tx_index: usize, output_index: usize) -> OutputLocation {
    OutputLocation::from_usize(Height(height), tx_index, output_index)
}

fn tx_location(height: u32, tx_index: usize) -> TransactionLocation {
    TransactionLocation::from_usize(Height(height), tx_index)
}

/// Returns a non-finalized chain above the finalized `tip`, with empty trees and a populated
/// value pool.
fn empty_chain_above(tip: Height) -> Chain {
    Chain::new(
        &Network::Mainnet,
        tip,
        NoteCommitmentTrees::default(),
        Default::default(),
        ValueBalance::fake_populated_pool(),
    )
}

/// Returns `block` ready to push onto `chain`, with `spent_utxos` as the coins it spends.
fn contextual_with(
    block: Arc<Block>,
    chain: &Chain,
    spent_utxos: HashMap<OutPoint, transparent::OrderedUtxo>,
) -> ContextuallyVerifiedBlock {
    ContextuallyVerifiedBlock::with_block_and_spent_utxos(
        block.prepare(),
        spent_utxos,
        DeferredPoolBalanceChange::zero(),
        &Network::Mainnet,
        chain.chain_value_pools,
    )
    .expect("the test block preserves value")
}

/// Runs the state's spend checks on `block` against `chain` and `db`, then returns the block
/// ready to push onto `chain`.
fn contextual(block: Arc<Block>, chain: &Chain, db: &ZebraDb) -> ContextuallyVerifiedBlock {
    let spent_utxos =
        check::utxo::transparent_spend(&block.clone().prepare(), chain, &chain.spent_utxos, db)
            .expect("the test block spends unspent coins");

    contextual_with(block, chain, spent_utxos)
}

/// A Mainnet chain that receives PQ coins at height 2, and at height 3 spends one, receives
/// another, and creates and spends a third in the same block.
struct TestChain {
    blocks: Vec<Arc<Block>>,
    /// Key A receives 30,000 at height 2, spent at height 3.
    a: transparent::PqLock,
    /// Key B receives 10,000 at height 2 and 25,000 at height 3, both unspent.
    b: transparent::PqLock,
    /// Key C receives 10,000 at height 3, spent in the same block.
    c: transparent::PqLock,
    /// Height 2: one legacy output, then PQ outputs to A and B.
    fund: Arc<Transaction>,
    /// Height 3: spends A's coin, pays one legacy output, then a PQ output to B.
    spend_a: Arc<Transaction>,
    /// Height 3: pays C.
    fund_c: Arc<Transaction>,
    /// Height 3: spends C's coin.
    spend_c: Arc<Transaction>,
}

fn test_chain() -> TestChain {
    let (a, b, c) = (pq_lock(0xa), pq_lock(0xb), pq_lock(0xc));

    let genesis = genesis();
    let coinbase1 = coinbase_tx(Height(1), 50_000);
    let block1 = child_block(&genesis, vec![coinbase1.clone()]);

    let fund = v7_tx(
        &[outpoint(&coinbase1, 0)],
        vec![legacy_output(10_000)],
        &[],
        vec![pq_output(30_000, a), pq_output(10_000, b)],
    );
    let block2 = child_block(&block1, vec![coinbase_tx(Height(2), 1_000), fund.clone()]);

    let spend_a = v7_tx(
        &[],
        vec![legacy_output(5_000)],
        &[outpoint(&fund, 1)],
        vec![pq_output(25_000, b)],
    );
    let fund_c = v7_tx(
        &[outpoint(&fund, 0)],
        Vec::new(),
        &[],
        vec![pq_output(10_000, c)],
    );
    let spend_c = v7_tx(
        &[],
        vec![legacy_output(10_000)],
        &[outpoint(&fund_c, 0)],
        Vec::new(),
    );
    let block3 = child_block(
        &block2,
        vec![
            coinbase_tx(Height(3), 2_000),
            spend_a.clone(),
            fund_c.clone(),
            spend_c.clone(),
        ],
    );

    TestChain {
        blocks: vec![genesis, block1, block2, block3],
        a,
        b,
        c,
        fund,
        spend_a,
        fund_c,
        spend_c,
    }
}

/// Returns a new ephemeral finalized state with `blocks` committed through the checkpoint path.
fn finalized_with(blocks: &[Arc<Block>]) -> FinalizedState {
    let mut state = FinalizedState::new(&Config::ephemeral(), &Network::Mainnet)
        .expect("the test state database opens");
    for block in blocks {
        commit(&mut state, block);
    }
    state
}

/// Returns the raw rows of the column families that hold the PQ key index, address rows
/// included.
fn pq_key_index_rows(db: &ZebraDb) -> Vec<BTreeMap<RawBytes, RawBytes>> {
    PQ_KEY_INDEX_COLUMN_FAMILIES
        .iter()
        .map(|cf| {
            let cf = db.cf_handle(cf).expect("the column family exists");
            db.zs_items_in_range_ordered(&cf, ..)
        })
        .collect()
}

/// Asserts the finalized PQ key index of a state synced to height 3 of [`test_chain`].
fn assert_index_at_height_3(db: &ZebraDb, chain: &TestChain) {
    let TestChain { a, b, c, .. } = chain;
    let utxos = |key| db.pq_key_utxos(key, ADDRESS_HEIGHTS_FULL_RANGE, None);
    let tx_ids = |key| db.pq_key_tx_ids(key, ADDRESS_HEIGHTS_FULL_RANGE, None);

    // A received one coin, which height 3 spent.
    assert_eq!(utxos(a), BTreeMap::new());
    assert_eq!(db.pq_key_balance(a), Some((amount(0), 30_000)));
    assert_eq!(
        tx_ids(a),
        [
            (tx_location(2, 1), chain.fund.hash()),
            (tx_location(3, 1), chain.spend_a.hash()),
        ]
        .into(),
    );

    // B's coins follow each transaction's legacy outputs: `fund` has one legacy output before
    // the PQ outputs to A and B, and `spend_a` has one before its PQ output.
    assert_eq!(
        utxos(b),
        [
            (location(2, 1, 2), pq_output(10_000, *b)),
            (location(3, 1, 1), pq_output(25_000, *b)),
        ]
        .into(),
    );
    assert_eq!(db.pq_key_balance(b), Some((amount(35_000), 35_000)));
    assert_eq!(
        tx_ids(b),
        [
            (tx_location(2, 1), chain.fund.hash()),
            (tx_location(3, 1), chain.spend_a.hash()),
        ]
        .into(),
    );

    // C's coin was created and spent in the same block. The reads skip spent coins, so check
    // that the block write deleted the coin's location row after inserting it.
    assert_eq!(utxos(c), BTreeMap::new());
    let c_location = db.pq_key_location(c).expect("C has a balance row");
    assert!(db
        .address_utxo_locations(c_location, ADDRESS_HEIGHTS_FULL_RANGE, None)
        .is_empty());
    assert_eq!(db.pq_key_balance(c), Some((amount(0), 10_000)));
    assert_eq!(
        tx_ids(c),
        [
            (tx_location(3, 2), chain.fund_c.hash()),
            (tx_location(3, 3), chain.spend_c.hash()),
        ]
        .into(),
    );

    // An unused key has no rows.
    let unused = pq_lock(0xd);
    assert_eq!(utxos(&unused), BTreeMap::new());
    assert_eq!(db.pq_key_balance(&unused), None);
}

/// A finalized balance read whose keys' balances add up to more than `MAX_MONEY` returns an
/// error instead of panicking. A read that a block commit interrupts can see such a total, and
/// the reader then retries or returns the error.
#[test]
fn finalized_balance_overflow_is_an_error() {
    let _init_guard = zebra_test::init();
    let state = finalized_with(&[genesis()]);
    let balance_by_pq_key = state.db.cf_handle(BALANCE_BY_PQ_KEY).unwrap();

    let keys: HashSet<_> = [pq_lock(0xa), pq_lock(0xb)].into();
    for (index, key) in keys.iter().enumerate() {
        let mut balance = AddressBalanceLocation::new(location(0, 0, index));
        balance
            .receive_value(Amount::try_from(MAX_MONEY).expect("valid amount"))
            .expect("a single balance is in range");
        state
            .db
            .put_cf(&balance_by_pq_key, key.as_bytes(), balance.as_bytes())
            .expect("the test row is written");
    }

    read::pq_key_balance(|| None, &state.db, keys)
        .expect_err("a total above MAX_MONEY is an error");
}

/// The block write credits each key for its PQ outputs, debits it for its spent PQ coins, and
/// links it to its unspent coins and its transactions.
#[test]
fn finalized_blocks_index_pq_receives_and_spends_by_key() {
    let _init_guard = zebra_test::init();
    let chain = test_chain();
    let state = finalized_with(&chain.blocks);
    let db = &state.db;

    assert_index_at_height_3(db, &chain);

    // The height range filters transactions by block.
    assert_eq!(
        db.pq_key_tx_ids(&chain.b, Height(2)..=Height(2), None),
        [(tx_location(2, 1), chain.fund.hash())].into(),
    );
    assert_eq!(
        db.pq_key_tx_ids(&chain.b, Height(3)..=Height(3), None),
        [(tx_location(3, 1), chain.spend_a.hash())].into(),
    );
    assert_eq!(
        db.pq_key_tx_ids(&chain.c, Height(1)..=Height(2), None),
        BTreeMap::new(),
    );

    // The limit keeps the first entries in chain order.
    assert_eq!(
        db.pq_key_utxos(&chain.b, ADDRESS_HEIGHTS_FULL_RANGE, Some(1)),
        [(location(2, 1, 2), pq_output(10_000, chain.b))].into(),
    );
}

/// The PQ key reads answer for a set of keys, in chain order across the keys.
#[test]
fn finalized_reads_answer_pq_key_queries_in_chain_order() {
    let _init_guard = zebra_test::init();
    let chain = test_chain();
    let state = finalized_with(&chain.blocks);
    let keys = HashSet::from([chain.a, chain.b, chain.c]);

    let utxos = |max_entries| {
        read::pq_key_utxos(
            || None::<Arc<Chain>>,
            &state.db,
            keys.clone(),
            ADDRESS_HEIGHTS_FULL_RANGE,
            max_entries,
        )
        .expect("the PQ key read succeeds")
        .utxos()
        .map(|(output, txid, location)| (*output, *txid, *location))
        .collect::<Vec<_>>()
    };
    let b_coins = [
        (
            pq_output(10_000, chain.b),
            chain.fund.hash(),
            location(2, 1, 2),
        ),
        (
            pq_output(25_000, chain.b),
            chain.spend_a.hash(),
            location(3, 1, 1),
        ),
    ];
    assert_eq!(utxos(None), b_coins);
    assert_eq!(utxos(Some(1)), b_coins[..1]);

    assert_eq!(
        read::pq_key_balance(|| None, &state.db, keys.clone()).expect("the PQ key read succeeds"),
        (amount(35_000), 75_000),
        "B holds both unspent coins; A, B and C received 30,000, 35,000 and 10,000",
    );

    let tx_ids = |max_entries| {
        read::pq_key_tx_ids(
            || None::<Arc<Chain>>,
            &state.db,
            keys.clone(),
            ADDRESS_HEIGHTS_FULL_RANGE,
            max_entries,
        )
        .expect("the PQ key read succeeds")
        .into_values()
        .collect::<Vec<_>>()
    };
    let all_tx_ids = [
        chain.fund.hash(),
        chain.spend_a.hash(),
        chain.fund_c.hash(),
        chain.spend_c.hash(),
    ];
    assert_eq!(tx_ids(None), all_tx_ids);
    assert_eq!(tx_ids(Some(3)), all_tx_ids[..3]);
}

/// The UTXO, balance and transaction ID reads apply a non-finalized block's PQ transfers to
/// the finalized index.
#[test]
fn reads_merge_the_finalized_index_with_the_best_chain() {
    let _init_guard = zebra_test::init();
    let chain = test_chain();
    let state = finalized_with(&chain.blocks[..3]);

    // Height 3 is non-finalized.
    let parent = empty_chain_above(Height(2));
    let block3 = contextual(chain.blocks[3].clone(), &parent, &state.db);
    let best_chain = Arc::new(
        parent
            .push(block3)
            .expect("height 3 extends the finalized tip"),
    );

    let keys = HashSet::from([chain.a, chain.b, chain.c]);
    let utxos = |max_entries| {
        read::pq_key_utxos(
            || Some(best_chain.clone()),
            &state.db,
            keys.clone(),
            ADDRESS_HEIGHTS_FULL_RANGE,
            max_entries,
        )
        .expect("the PQ key read succeeds")
        .utxos()
        .map(|(output, txid, location)| (*output, *txid, *location))
        .collect::<Vec<_>>()
    };
    let b_coins = [
        (
            pq_output(10_000, chain.b),
            chain.fund.hash(),
            location(2, 1, 2),
        ),
        (
            pq_output(25_000, chain.b),
            chain.spend_a.hash(),
            location(3, 1, 1),
        ),
    ];
    assert_eq!(
        utxos(None),
        b_coins,
        "the chain spends A's finalized coin, adds B's second coin, and nets out C's coin",
    );
    assert_eq!(utxos(Some(1)), b_coins[..1]);

    let balance = |keys: &[transparent::PqLock]| {
        read::pq_key_balance(
            || Some(best_chain.clone()),
            &state.db,
            keys.iter().copied().collect(),
        )
        .expect("the PQ key read succeeds")
    };
    assert_eq!(
        balance(&[chain.a]),
        (amount(0), 30_000),
        "the chain spends A's finalized coin",
    );
    assert_eq!(
        balance(&[chain.b]),
        (amount(35_000), 35_000),
        "the chain adds B's second coin to its finalized coin",
    );
    assert_eq!(
        balance(&[chain.c]),
        (amount(0), 10_000),
        "the chain creates and spends C's only coin",
    );
    assert_eq!(
        balance(&[chain.a, chain.b, chain.c]),
        (amount(35_000), 75_000)
    );

    let tx_ids = |range, max_entries| {
        read::pq_key_tx_ids(
            || Some(best_chain.clone()),
            &state.db,
            keys.clone(),
            range,
            max_entries,
        )
        .expect("the PQ key read succeeds")
        .into_values()
        .collect::<Vec<transaction::Hash>>()
    };
    let all_tx_ids = [
        chain.fund.hash(),
        chain.spend_a.hash(),
        chain.fund_c.hash(),
        chain.spend_c.hash(),
    ];
    assert_eq!(tx_ids(ADDRESS_HEIGHTS_FULL_RANGE, None), all_tx_ids);
    assert_eq!(tx_ids(ADDRESS_HEIGHTS_FULL_RANGE, Some(3)), all_tx_ids[..3]);
    assert_eq!(tx_ids(Height(3)..=Height(3), None), all_tx_ids[1..]);
    assert_eq!(tx_ids(Height(0)..=Height(2), None), all_tx_ids[..1]);
}

/// A block that pays a key more than half of `MAX_MONEY`, then spends that coin back to the
/// same key, leaves the key with one coin.
///
/// The best chain sums the block's transfers in a wider type, so its order doesn't matter. The
/// finalized writer keeps each balance inside the money range, so it must debit a
/// transaction's spent coins before it credits its outputs. Crediting first would count both
/// coins and overflow.
#[test]
fn best_chain_debits_a_pq_self_spend_before_crediting_it() {
    let _init_guard = zebra_test::init();
    let key = pq_lock(0xa);
    let value = 11_000_000 * COIN;
    let fee = 1_000;

    let genesis = genesis();
    let coinbase1 = coinbase_tx(Height(1), value);
    let block1 = child_block(&genesis, vec![coinbase1.clone()]);
    let mut state = finalized_with(&[genesis, block1.clone()]);

    let funding = outpoint(&coinbase1, 0);
    let receive = v7_tx(&[funding], Vec::new(), &[], vec![pq_output(value, key)]);
    let pq_coin = outpoint(&receive, 0);
    let respend = v7_tx(
        &[],
        Vec::new(),
        &[pq_coin],
        vec![pq_output(value - fee, key)],
    );
    let block2 = child_block(
        &block1,
        vec![coinbase_tx(Height(2), fee), receive, respend.clone()],
    );
    let expected = (amount(value - fee), u64::try_from(2 * value - fee).unwrap());

    // Height 2 is non-finalized. The spend check refuses a spend of the immature height 1
    // coinbase, so the test supplies the spent coins.
    let parent = empty_chain_above(Height(1));
    let spent_utxos = HashMap::from([
        (
            funding,
            state.db.utxo(&funding).expect("height 1 is finalized"),
        ),
        (
            pq_coin,
            block2.clone().prepare().new_outputs[&pq_coin].clone(),
        ),
    ]);
    let block2_contextual = contextual_with(block2.clone(), &parent, spent_utxos);
    let best_chain = parent
        .push(block2_contextual)
        .expect("height 2 extends the finalized tip");
    let (balance, received) =
        best_chain.partial_pq_balance_change_from(&HashSet::from([key]), Height(2));
    assert_eq!((balance.constrain().unwrap(), received), expected);

    // The finalized writer gets the same totals.
    commit(&mut state, &block2);
    assert_eq!(state.db.pq_key_balance(&key), Some(expected));
    assert_eq!(
        state
            .db
            .pq_key_utxos(&key, ADDRESS_HEIGHTS_FULL_RANGE, None),
        [(location(2, 2, 0), pq_output(value - fee, key))].into(),
    );
}

/// The PQ key reads take a new best chain snapshot when finalization dropped the fork of the
/// one they took, instead of applying its transfers over the competing finalized block, and
/// fail if every snapshot is on the dropped fork.
#[test]
fn pq_key_reads_retry_a_dropped_fork_with_a_new_snapshot() {
    let _init_guard = zebra_test::init();
    let chain = test_chain();
    let mut state = finalized_with(&chain.blocks[..2]);
    let block1 = &chain.blocks[1];

    // The fork is the test chain's heights 2 and 3. Its height 2 spends the finalized height 1
    // coinbase, which the spend check refuses on Mainnet, so the test supplies that coin.
    let coinbase1 = outpoint(&block1.transactions[0], 0);
    let parent = empty_chain_above(Height(1));
    let fork2 = contextual_with(
        chain.blocks[2].clone(),
        &parent,
        HashMap::from([(
            coinbase1,
            state.db.utxo(&coinbase1).expect("height 1 is finalized"),
        )]),
    );
    let fork = parent
        .push(fork2)
        .expect("the fork's height 2 extends the finalized tip");
    let fork3 = contextual(chain.blocks[3].clone(), &fork, &state.db);
    let dropped = Arc::new(
        fork.push(fork3)
            .expect("the fork's height 3 extends its height 2"),
    );

    // Finalization commits a competing height 2 that pays no PQ key.
    let winner = later(child_block(block1, vec![coinbase_tx(Height(2), 7_000)]), 1);
    commit(&mut state, &winner);

    let keys = HashSet::from([chain.a, chain.b, chain.c]);
    assert!(
        !dropped
            .partial_pq_utxo_changes(&keys, &ADDRESS_HEIGHTS_FULL_RANGE, None)
            .0
            .is_empty(),
        "the dropped fork pays the keys",
    );

    // Each read returns its result, or whether it failed, and the number of snapshots it took.
    // The snapshots are `chains` in turn, then the last one again.
    let snapshots = |chains: &[Option<Arc<Chain>>]| {
        let chains = chains.to_vec();
        let calls = Rc::new(Cell::new(0));
        let counter = calls.clone();
        let latest_chain = move || {
            let call = counter.get();
            counter.set(call + 1);
            chains[call.min(chains.len() - 1)].clone()
        };
        (latest_chain, calls)
    };
    let utxo_count = |chains: &[Option<Arc<Chain>>]| {
        let (latest_chain, calls) = snapshots(chains);
        let utxos = read::pq_key_utxos(
            latest_chain,
            &state.db,
            keys.clone(),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        );
        (utxos.map(|utxos| utxos.utxos().count()).ok(), calls.get())
    };
    let balance = |chains: &[Option<Arc<Chain>>], keys: &[transparent::PqLock]| {
        let (latest_chain, calls) = snapshots(chains);
        let balance = read::pq_key_balance(latest_chain, &state.db, keys.iter().copied().collect());
        (balance.ok(), calls.get())
    };
    let tx_id_count = |chains: &[Option<Arc<Chain>>]| {
        let (latest_chain, calls) = snapshots(chains);
        let tx_ids = read::pq_key_tx_ids(
            latest_chain,
            &state.db,
            keys.clone(),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        );
        (tx_ids.map(|tx_ids| tx_ids.len()).ok(), calls.get())
    };

    // A read that took the dropped fork takes a new snapshot. Here the new best chain has no
    // blocks above the finalized tip, so the read returns the finalized state, which pays no PQ
    // key. The fork's height 3 pays B, and spends A's coin from the fork's height 2.
    let retried = [Some(dropped.clone()), None];
    assert_eq!(utxo_count(&retried), (Some(0), 2));
    assert_eq!(balance(&retried, &[chain.b]), (Some((amount(0), 0)), 2));
    assert_eq!(
        balance(&retried, &[chain.a, chain.b, chain.c]),
        (Some((amount(0), 0)), 2)
    );
    assert_eq!(tx_id_count(&retried), (Some(0), 2));

    // A read whose every snapshot is on the dropped fork fails after its retries.
    let attempts = 1 + read::FINALIZED_STATE_QUERY_RETRIES;
    let dropped_only = [Some(dropped)];
    assert_eq!(utxo_count(&dropped_only), (None, attempts));
    assert_eq!(balance(&dropped_only, &[chain.b]), (None, attempts));
    assert_eq!(tx_id_count(&dropped_only), (None, attempts));
}

/// PQ key rows and address rows share the location column families. Each reader returns only
/// its own rows, even for a transaction that pays both an address and PQ keys. No key location
/// equals an address location, and the address index never indexes a PQ coin.
#[test]
fn pq_key_and_address_rows_share_the_location_column_families() {
    let _init_guard = zebra_test::init();
    let chain = test_chain();
    let state = finalized_with(&chain.blocks);
    let db = &state.db;
    let address = address();

    // `fund` pays the address at output 0, then A and B at outputs 1 and 2. The address
    // location is a legacy output, and each key location is a PQ output.
    let address_location = location(1, 0, 0);
    assert_eq!(db.address_location(&address), Some(address_location));
    let key_locations = [
        (chain.a, location(2, 1, 1)),
        (chain.b, location(2, 1, 2)),
        (chain.c, location(3, 2, 0)),
    ];
    for (key, key_location) in key_locations {
        assert_eq!(db.pq_key_location(&key), Some(key_location));
    }

    // The address reads skip the PQ coins.
    let address_utxos = db.address_utxos(&address, ADDRESS_HEIGHTS_FULL_RANGE, None);
    assert_eq!(
        address_utxos.keys().copied().collect::<Vec<_>>(),
        [
            location(2, 0, 0),
            location(3, 0, 0),
            location(3, 1, 0),
            location(3, 3, 0),
        ],
    );
    assert!(address_utxos
        .values()
        .all(|output| output.address(&Network::Mainnet) == Some(address)));
    assert_eq!(db.address_balance(&address), Some((amount(18_000), 78_000)));
    let address_tx_ids = db.address_tx_ids(&address, ADDRESS_HEIGHTS_FULL_RANGE, None);
    assert_eq!(
        address_tx_ids.keys().copied().collect::<Vec<_>>(),
        [
            tx_location(1, 0),
            tx_location(2, 0),
            tx_location(2, 1),
            tx_location(3, 0),
            tx_location(3, 1),
            tx_location(3, 2),
            tx_location(3, 3),
        ],
    );

    // The PQ key reads skip the legacy coins and the coinbases.
    assert_index_at_height_3(db, &chain);

    // Every unspent output row starts with the address location or a key location, and each
    // owner has the rows its reads return.
    let cf = db
        .cf_handle("utxo_loc_by_transparent_addr_loc")
        .expect("the column family exists");
    let rows: BTreeMap<AddressUnspentOutput, ()> = db.zs_items_in_range_ordered(&cf, ..);
    let mut rows_by_owner: HashMap<OutputLocation, usize> = HashMap::new();
    for row in rows.keys() {
        *rows_by_owner.entry(row.address_location()).or_default() += 1;
    }
    let pq_utxo_count = |key| db.pq_key_utxos(key, ADDRESS_HEIGHTS_FULL_RANGE, None).len();
    let expected_rows_by_owner: HashMap<OutputLocation, usize> =
        std::iter::once((address_location, address_utxos.len()))
            .chain(
                key_locations
                    .iter()
                    .map(|(key, key_location)| (*key_location, pq_utxo_count(key)))
                    .filter(|(_, count)| *count > 0),
            )
            .collect();
    assert_eq!(rows_by_owner, expected_rows_by_owner);

    // The transaction rows hold the address rows and the PQ key rows, and nothing else.
    let pq_tx_count: usize = key_locations
        .iter()
        .map(|(key, _)| {
            db.pq_key_tx_ids(key, ADDRESS_HEIGHTS_FULL_RANGE, None)
                .len()
        })
        .sum();
    assert_eq!(
        pq_key_index_rows(db)[1].len(),
        address_tx_ids.len() + pq_tx_count,
    );
}

/// A coinbase PQ output is indexed under its key like any other PQ output.
#[test]
fn finalized_blocks_index_a_coinbase_pq_output() {
    let _init_guard = zebra_test::init();
    let chain = test_chain();
    let key = pq_lock(0xd);
    let mut state = finalized_with(&chain.blocks[..3]);

    let coinbase = v7_coinbase(Height(3), 2_000, vec![pq_output(4_000, key)]);
    let block3 = child_block(&chain.blocks[2], vec![coinbase.clone()]);
    commit(&mut state, &block3);

    // The coinbase has one legacy output before its PQ output.
    let db = &state.db;
    assert_eq!(db.pq_key_balance(&key), Some((amount(4_000), 4_000)));
    assert_eq!(
        db.pq_key_utxos(&key, ADDRESS_HEIGHTS_FULL_RANGE, None),
        [(location(3, 0, 1), pq_output(4_000, key))].into(),
    );
    assert_eq!(
        db.pq_key_tx_ids(&key, ADDRESS_HEIGHTS_FULL_RANGE, None),
        [(tx_location(3, 0), coinbase.hash())].into(),
    );
}

/// A key whose only coin has zero value keeps its balance row, which holds a zero balance and a
/// zero received total. The row anchors the coin's location rows, so a later block can spend
/// the coin.
#[test]
fn finalized_index_keeps_the_balance_row_of_a_zero_value_pq_coin() {
    let _init_guard = zebra_test::init();
    let chain = test_chain();
    let key = pq_lock(0x20);
    let mut state = finalized_with(&chain.blocks[..3]);

    let create = v7_tx(
        &[outpoint(&chain.fund, 0)],
        vec![legacy_output(10_000)],
        &[],
        vec![pq_output(0, key)],
    );
    let block3 = child_block(
        &chain.blocks[2],
        vec![coinbase_tx(Height(3), 1), create.clone()],
    );
    commit(&mut state, &block3);

    let utxos = |db: &ZebraDb| db.pq_key_utxos(&key, ADDRESS_HEIGHTS_FULL_RANGE, None);
    assert_eq!(state.db.pq_key_balance(&key), Some((amount(0), 0)));
    assert_eq!(state.db.pq_key_location(&key), Some(location(3, 1, 1)));
    assert_eq!(
        utxos(&state.db),
        [(location(3, 1, 1), pq_output(0, key))].into()
    );

    let spend = v7_tx(&[], Vec::new(), &[outpoint(&create, 1)], Vec::new());
    let block4 = child_block(&block3, vec![coinbase_tx(Height(4), 1), spend.clone()]);
    commit(&mut state, &block4);

    assert_eq!(
        state.db.pq_key_balance(&key),
        Some((amount(0), 0)),
        "the spend keeps the zero balance row",
    );
    assert_eq!(utxos(&state.db), BTreeMap::new());
    assert_eq!(
        state
            .db
            .pq_key_tx_ids(&key, ADDRESS_HEIGHTS_FULL_RANGE, None),
        [
            (tx_location(3, 1), create.hash()),
            (tx_location(4, 1), spend.hash()),
        ]
        .into(),
    );
}

/// The expected PQ key index entries of one key: its balance and received total, its unspent
/// coins, and its transactions.
type KeyIndex = (
    (Amount<NonNegative>, u64),
    BTreeMap<OutputLocation, transparent::PqOutput>,
    BTreeMap<TransactionLocation, transaction::Hash>,
);

/// Asserts that the reads of each key in `expected` merge `best_chain` with `db` into the
/// expected index entries.
fn assert_reads(
    best_chain: Option<&Arc<Chain>>,
    db: &ZebraDb,
    expected: &[(transparent::PqLock, KeyIndex)],
    step: &str,
) {
    for (key, (balance, utxos, tx_ids)) in expected {
        let keys = HashSet::from([*key]);
        assert_eq!(
            read::pq_key_balance(|| best_chain.cloned(), db, keys.clone()).unwrap(),
            *balance,
            "balance of {key:?} {step}",
        );

        let read_utxos = read::pq_key_utxos(
            || best_chain.cloned(),
            db,
            keys.clone(),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .unwrap();
        let read_utxos: BTreeMap<_, _> = read_utxos
            .utxos()
            .map(|(output, _txid, location)| (*location, *output))
            .collect();
        assert_eq!(read_utxos, *utxos, "coins of {key:?} {step}");

        let read_tx_ids = read::pq_key_tx_ids(
            || best_chain.cloned(),
            db,
            keys,
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .unwrap();
        assert_eq!(read_tx_ids, *tx_ids, "transactions of {key:?} {step}");
    }
}

/// Connects two forks above a finalized prefix, switches between them, finalizes the surviving
/// fork, and reopens the database. At each step, the PQ key reads match fixed expectations.
/// After the reopen, the index rows match a new database that commits only the surviving
/// chain, and a later block can spend the surviving zero-value coin.
#[test]
fn pq_key_index_survives_connect_fork_finalize_and_reopen() {
    let _init_guard = zebra_test::init();
    let network = Network::Mainnet;
    let (a, b, c, z) = (pq_lock(0xa1), pq_lock(0xb2), pq_lock(0xc3), pq_lock(0x20));
    let hashes = |transactions: &[&Arc<Transaction>], locations: &[(u32, usize)]| {
        locations
            .iter()
            .zip(transactions)
            .map(|((height, tx_index), transaction)| {
                (tx_location(*height, *tx_index), transaction.hash())
            })
            .collect::<BTreeMap<_, _>>()
    };

    // Finalized heights 0 to 2. Height 2 moves the height 1 coinbase into a legacy coin and
    // PQ coins to A and B, so the forks never spend a coinbase coin.
    let genesis = genesis();
    let coinbase1 = coinbase_tx(Height(1), 500_000);
    let block1 = child_block(&genesis, vec![coinbase1.clone()]);
    let split = v7_tx(
        &[outpoint(&coinbase1, 0)],
        vec![legacy_output(400_000)],
        &[],
        vec![pq_output(60_000, a), pq_output(40_000, b)],
    );
    let block2 = child_block(&block1, vec![coinbase_tx(Height(2), 1), split.clone()]);
    let (legacy_coin, a_coin, b_coin) = (
        outpoint(&split, 0),
        outpoint(&split, 1),
        outpoint(&split, 2),
    );

    // Fork 1, heights 3 and 4. It moves A's coin to B, pays a zero-value coin to Z and a coin
    // to A, respends B's first coin to B, and creates and spends a coin of C in one block.
    let a_to_b = v7_tx(&[], Vec::new(), &[a_coin], vec![pq_output(60_000, b)]);
    let pay_z_and_a = v7_tx(
        &[legacy_coin],
        vec![legacy_output(390_000)],
        &[],
        vec![pq_output(0, z), pq_output(10_000, a)],
    );
    let fork1_3 = child_block(
        &block2,
        vec![
            coinbase_tx(Height(3), 1),
            a_to_b.clone(),
            pay_z_and_a.clone(),
        ],
    );
    let b_to_b = v7_tx(&[], Vec::new(), &[b_coin], vec![pq_output(40_000, b)]);
    let pay_c = v7_tx(
        &[outpoint(&pay_z_and_a, 0)],
        vec![legacy_output(380_000)],
        &[],
        vec![pq_output(10_000, c)],
    );
    let spend_c = v7_tx(
        &[],
        vec![legacy_output(10_000)],
        &[outpoint(&pay_c, 1)],
        Vec::new(),
    );
    let fork1_4 = child_block(
        &fork1_3,
        vec![
            coinbase_tx(Height(4), 1),
            b_to_b.clone(),
            pay_c.clone(),
            spend_c.clone(),
        ],
    );

    // Fork 2, heights 3 to 5, so it has more work than fork 1. It pays C, spends B's coin, and
    // moves C's coin to A.
    let pay_c_2 = v7_tx(
        &[legacy_coin],
        vec![legacy_output(300_000)],
        &[],
        vec![pq_output(100_000, c)],
    );
    let fork2_3 = later(
        child_block(&block2, vec![coinbase_tx(Height(3), 1), pay_c_2.clone()]),
        1,
    );
    let spend_b = v7_tx(&[], vec![legacy_output(40_000)], &[b_coin], Vec::new());
    let fork2_4 = child_block(&fork2_3, vec![coinbase_tx(Height(4), 1), spend_b.clone()]);
    let c_to_a = v7_tx(
        &[],
        Vec::new(),
        &[outpoint(&pay_c_2, 1)],
        vec![pq_output(100_000, a)],
    );
    let fork2_5 = child_block(&fork2_4, vec![coinbase_tx(Height(5), 1), c_to_a.clone()]);

    // The index entries of each key after height 2, fork 1 and fork 2.
    let after_height_2 = [
        (
            a,
            (
                (amount(60_000), 60_000),
                [(location(2, 1, 1), pq_output(60_000, a))].into(),
                hashes(&[&split], &[(2, 1)]),
            ),
        ),
        (
            b,
            (
                (amount(40_000), 40_000),
                [(location(2, 1, 2), pq_output(40_000, b))].into(),
                hashes(&[&split], &[(2, 1)]),
            ),
        ),
        (c, ((amount(0), 0), BTreeMap::new(), BTreeMap::new())),
        (z, ((amount(0), 0), BTreeMap::new(), BTreeMap::new())),
    ];
    let after_fork_1 = [
        (
            a,
            (
                (amount(10_000), 70_000),
                [(location(3, 2, 2), pq_output(10_000, a))].into(),
                hashes(&[&split, &a_to_b, &pay_z_and_a], &[(2, 1), (3, 1), (3, 2)]),
            ),
        ),
        (
            b,
            (
                (amount(100_000), 140_000),
                [
                    (location(3, 1, 0), pq_output(60_000, b)),
                    (location(4, 1, 0), pq_output(40_000, b)),
                ]
                .into(),
                hashes(&[&split, &a_to_b, &b_to_b], &[(2, 1), (3, 1), (4, 1)]),
            ),
        ),
        (
            c,
            (
                (amount(0), 10_000),
                BTreeMap::new(),
                hashes(&[&pay_c, &spend_c], &[(4, 2), (4, 3)]),
            ),
        ),
        (
            z,
            (
                (amount(0), 0),
                [(location(3, 2, 1), pq_output(0, z))].into(),
                hashes(&[&pay_z_and_a], &[(3, 2)]),
            ),
        ),
    ];
    let after_fork_2 = [
        (
            a,
            (
                (amount(160_000), 160_000),
                [
                    (location(2, 1, 1), pq_output(60_000, a)),
                    (location(5, 1, 0), pq_output(100_000, a)),
                ]
                .into(),
                hashes(&[&split, &c_to_a], &[(2, 1), (5, 1)]),
            ),
        ),
        (
            b,
            (
                (amount(0), 40_000),
                BTreeMap::new(),
                hashes(&[&split, &spend_b], &[(2, 1), (4, 1)]),
            ),
        ),
        (
            c,
            (
                (amount(0), 100_000),
                BTreeMap::new(),
                hashes(&[&pay_c_2, &c_to_a], &[(3, 1), (5, 1)]),
            ),
        ),
        (z, ((amount(0), 0), BTreeMap::new(), BTreeMap::new())),
    ];

    // Finalize heights 0 to 2 in a database on disk.
    let dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        cache_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    let mut state = FinalizedState::new(&config, &network).expect("the test state opens");
    for block in [&genesis, &block1, &block2] {
        commit(&mut state, block);
    }
    assert_reads(None, &state.db, &after_height_2, "after height 2");

    // Connect fork 1.
    let mut non_finalized = NonFinalizedState::new(&network);
    non_finalized
        .commit_new_chain(fork1_3.clone().prepare(), &state.db)
        .expect("fork 1 height 3 is valid");
    non_finalized
        .commit_block(fork1_4.clone().prepare(), &state.db)
        .expect("fork 1 height 4 is valid");
    assert_reads(
        non_finalized.best_chain(),
        &state.db,
        &after_fork_1,
        "on fork 1",
    );

    // Connect fork 2, which becomes the best chain.
    non_finalized
        .commit_new_chain(fork2_3.clone().prepare(), &state.db)
        .expect("fork 2 height 3 is valid");
    for block in [&fork2_4, &fork2_5] {
        non_finalized
            .commit_block(block.clone().prepare(), &state.db)
            .expect("fork 2 is valid");
    }
    assert_eq!(non_finalized.best_tip(), Some((Height(5), fork2_5.hash())));
    assert_reads(
        non_finalized.best_chain(),
        &state.db,
        &after_fork_2,
        "on fork 2",
    );

    // Drop fork 2, so fork 1 is the best chain again.
    non_finalized
        .invalidate_block(fork2_3.hash())
        .expect("fork 2 is in the non-finalized state");
    assert_eq!(non_finalized.best_tip(), Some((Height(4), fork1_4.hash())));
    assert_reads(
        non_finalized.best_chain(),
        &state.db,
        &after_fork_1,
        "back on fork 1",
    );

    // Finalize fork 1.
    for _ in 0..2 {
        let finalizable = non_finalized.finalize();
        state
            .commit_finalized_direct(finalizable, None, "PQ key index tests")
            .expect("fork 1 finalizes");
    }
    assert_eq!(state.db.tip(), Some((Height(4), fork1_4.hash())));
    assert_reads(None, &state.db, &after_fork_1, "after finalizing fork 1");

    // Reopen the database.
    drop(state);
    let mut state = FinalizedState::new(&config, &network).expect("the test state reopens");
    assert_reads(None, &state.db, &after_fork_1, "after the reopen");

    // The index rows match a new database that commits only the surviving chain.
    let fresh = finalized_with(&[genesis, block1, block2, fork1_3, fork1_4.clone()]);
    assert_eq!(pq_key_index_rows(&state.db), pq_key_index_rows(&fresh.db));

    // A later block spends Z's zero-value coin, and Z keeps its balance row.
    let spend_z = v7_tx(&[], Vec::new(), &[outpoint(&pay_z_and_a, 1)], Vec::new());
    let block5 = child_block(&fork1_4, vec![coinbase_tx(Height(5), 1), spend_z.clone()]);
    commit(&mut state, &block5);
    assert_eq!(state.db.pq_key_balance(&z), Some((amount(0), 0)));
    assert_reads(
        None,
        &state.db,
        &[(
            z,
            (
                (amount(0), 0),
                BTreeMap::new(),
                hashes(&[&pay_z_and_a, &spend_z], &[(3, 2), (5, 1)]),
            ),
        )],
        "after spending Z's coin",
    );
}

/// Opens a primary database on disk with [`test_chain`] committed and flushed, plus a read-only
/// secondary instance following the same directory.
fn primary_and_secondary_with_test_chain() -> (tempfile::TempDir, FinalizedState, ZebraDb, TestChain)
{
    let chain = test_chain();
    let dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        cache_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    let mut primary = FinalizedState::new_with_debug(&config, &Network::Mainnet, true, false)
        .expect("the primary test state opens");
    for block in &chain.blocks {
        commit(&mut primary, block);
    }
    primary.db.flush().expect("primary database flushes");

    let (_read_service, secondary, _sender) =
        crate::init_read_only(config, &Network::Mainnet).expect("the secondary database opens");
    assert!(secondary.is_read_only());

    (dir, primary, secondary, chain)
}

/// Secondary WAL catch-up is not atomic across column families, so UTXO index columns can expose
/// outputs before `hash_by_tx_loc` has their transaction hashes. Secondary UTXO reads must return
/// a retryable error instead of panicking, while primary reads keep their consistency assertion.
#[test]
fn secondary_utxo_reads_fail_cleanly_when_tx_hashes_lag() {
    use crate::service::finalized_state::disk_db::{DiskWriteBatch, WriteDisk};

    let _init_guard = zebra_test::init();
    let (_dir, primary, secondary, chain) = primary_and_secondary_with_test_chain();
    let addresses = HashSet::from([address()]);
    let keys = HashSet::from([chain.a, chain.b, chain.c]);

    // When all columns are caught up, secondary UTXO reads succeed for both addresses and PQ keys.
    assert_eq!(
        read::address_utxos(
            &Network::Mainnet,
            || None::<Arc<Chain>>,
            &secondary,
            addresses.clone(),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .expect("caught-up secondary address UTXO read succeeds")
        .utxos()
        .count(),
        4,
    );
    assert_eq!(
        read::pq_key_utxos(
            || None::<Arc<Chain>>,
            &secondary,
            keys.clone(),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .expect("caught-up secondary PQ UTXO read succeeds")
        .utxos()
        .count(),
        2,
    );

    // Expose height 3's UTXOs (`spend_a` pays both `address()` and `chain.b`) without its entry in
    // `hash_by_tx_loc`, matching non-atomic secondary WAL catch-up.
    let lagging_loc = tx_location(3, 1);
    let hashes_cf = primary.db.cf_handle("hash_by_tx_loc").unwrap();
    let mut delete_hash = DiskWriteBatch::new();
    delete_hash.zs_delete(&hashes_cf, lagging_loc);
    primary.db.write_batch(delete_hash).unwrap();
    primary.db.flush().unwrap();
    secondary.try_catch_up_with_primary().unwrap();

    // Secondary UTXO reads return an error instead of panicking.
    read::address_utxos(
        &Network::Mainnet,
        || None::<Arc<Chain>>,
        &secondary,
        addresses.clone(),
        ADDRESS_HEIGHTS_FULL_RANGE,
        None,
    )
    .expect_err("lagging hash_by_tx_loc on secondary returns an error for address UTXOs");

    read::pq_key_utxos(
        || None::<Arc<Chain>>,
        &secondary,
        keys.clone(),
        ADDRESS_HEIGHTS_FULL_RANGE,
        None,
    )
    .expect_err("lagging hash_by_tx_loc on secondary returns an error for PQ key UTXOs");

    // Primary write batches are atomic, so a missing hash on the primary database still panics.
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = read::address_utxos(
            &Network::Mainnet,
            || None::<Arc<Chain>>,
            &primary.db,
            addresses.clone(),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        );
    }))
    .is_err());

    // If the secondary catches up during a retry attempt, the UTXO read recovers cleanly.
    let attempts = Cell::new(0);
    let utxos = read::pq_key_utxos(
        || {
            let attempt = attempts.get();
            attempts.set(attempt + 1);
            if attempt == 1 {
                let mut restore_hash = DiskWriteBatch::new();
                restore_hash.zs_insert(&hashes_cf, lagging_loc, chain.spend_a.hash());
                primary.db.write_batch(restore_hash).unwrap();
                primary.db.flush().unwrap();
                secondary.try_catch_up_with_primary().unwrap();
            }
            None::<Arc<Chain>>
        },
        &secondary,
        keys,
        ADDRESS_HEIGHTS_FULL_RANGE,
        None,
    )
    .expect("secondary PQ UTXO read recovers once WAL catch-up completes");
    assert_eq!(attempts.get(), 2);
    assert_eq!(utxos.utxos().count(), 2);
}

/// Secondary transaction ID reads must return a retryable error instead of panicking when
/// `tx_loc_by_transparent_addr_loc` exposes locations ahead of `hash_by_tx_loc` during WAL
/// catch-up, while primary reads keep their consistency assertion.
#[test]
fn secondary_tx_id_reads_fail_cleanly_when_tx_hashes_lag() {
    use crate::service::finalized_state::disk_db::{DiskWriteBatch, WriteDisk};

    let _init_guard = zebra_test::init();
    let (_dir, primary, secondary, chain) = primary_and_secondary_with_test_chain();
    let addresses = HashSet::from([address()]);
    let keys = HashSet::from([chain.a, chain.b, chain.c]);

    let lagging_loc = tx_location(3, 1);
    let hashes_cf = primary.db.cf_handle("hash_by_tx_loc").unwrap();
    let mut delete_hash = DiskWriteBatch::new();
    delete_hash.zs_delete(&hashes_cf, lagging_loc);
    primary.db.write_batch(delete_hash).unwrap();
    primary.db.flush().unwrap();
    secondary.try_catch_up_with_primary().unwrap();

    // Secondary transaction ID reads return an error instead of panicking.
    read::transparent_tx_ids(
        || None::<Arc<Chain>>,
        &secondary,
        addresses.clone(),
        ADDRESS_HEIGHTS_FULL_RANGE,
        None,
    )
    .expect_err("lagging hash_by_tx_loc on secondary returns an error for address tx IDs");

    read::pq_key_tx_ids(
        || None::<Arc<Chain>>,
        &secondary,
        keys.clone(),
        ADDRESS_HEIGHTS_FULL_RANGE,
        None,
    )
    .expect_err("lagging hash_by_tx_loc on secondary returns an error for PQ key tx IDs");

    // Primary write batches are atomic, so a missing hash on the primary database still panics.
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = read::transparent_tx_ids(
            || None::<Arc<Chain>>,
            &primary.db,
            addresses.clone(),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        );
    }))
    .is_err());

    // If the secondary catches up during a retry attempt, the tx ID read recovers cleanly.
    let attempts = Cell::new(0);
    let tx_ids = read::pq_key_tx_ids(
        || {
            let attempt = attempts.get();
            attempts.set(attempt + 1);
            if attempt == 1 {
                let mut restore_hash = DiskWriteBatch::new();
                restore_hash.zs_insert(&hashes_cf, lagging_loc, chain.spend_a.hash());
                primary.db.write_batch(restore_hash).unwrap();
                primary.db.flush().unwrap();
                secondary.try_catch_up_with_primary().unwrap();
            }
            None::<Arc<Chain>>
        },
        &secondary,
        keys,
        ADDRESS_HEIGHTS_FULL_RANGE,
        None,
    )
    .expect("secondary PQ tx ID read recovers once WAL catch-up completes");
    assert_eq!(attempts.get(), 2);
    assert_eq!(tx_ids.len(), 4);
}
