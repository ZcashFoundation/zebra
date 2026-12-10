//! Post-quantum (PQ) coins in the finalized state: written by the block commit path, spent by
//! later blocks, indexed by their spenders, and checked for coinbase maturity. Also checks that a
//! v29 database is reused without rewriting its UTXO rows.
//!
//! The blocks are committed as checkpoint blocks, which skip transaction verification, so they
//! can hold PQ entries that the verifiers still refuse.

use std::{collections::HashMap, sync::Arc};

use zebra_chain::{
    amount::{Amount, NonNegative},
    block::{Block, Height},
    parallel::tree::NoteCommitmentTrees,
    parameters::{testnet::ConfiguredActivationHeights, Network, NetworkKind},
    serialization::ZcashDeserializeInto,
    transaction::{LockTime, Transaction},
    transparent::{self, Address, Input, OutPoint, Output},
    value_balance::ValueBalance,
};

use crate::{
    service::{
        check,
        finalized_state::{FinalizedState, ZebraDb},
        non_finalized_state::Chain,
        read,
    },
    tests::setup::{legacy_input, pq_input, pq_output, v7_transaction},
    CheckpointVerifiedBlock, CommitBlockError, Config, SemanticallyVerifiedBlock,
    ValidateContextError,
};

pub(super) fn amount(zatoshis: i64) -> Amount<NonNegative> {
    Amount::try_from(zatoshis).expect("test amounts are valid")
}

pub(super) fn address() -> Address {
    Address::from_script_hash(NetworkKind::Mainnet, [0x42; 20])
}

pub(super) fn outpoint(transaction: &Transaction, index: u32) -> OutPoint {
    OutPoint {
        hash: transaction.hash(),
        index,
    }
}

/// Returns a coinbase transaction at `height` that pays `zatoshis` to [`address`].
pub(super) fn coinbase_tx(height: Height, zatoshis: i64) -> Arc<Transaction> {
    Arc::new(Transaction::test_v1(
        vec![Input::Coinbase {
            height,
            data: vec![0],
            sequence: u32::MAX,
        }],
        vec![Output::new(amount(zatoshis), address().script())],
        LockTime::unlocked(),
    ))
}

/// Returns a child of `parent` with `transactions`. The first transaction must be a coinbase.
pub(super) fn child_block(parent: &Block, transactions: Vec<Arc<Transaction>>) -> Arc<Block> {
    let mut header = *parent.header;
    header.previous_block_hash = parent.hash();

    Arc::new(Block {
        header: Arc::new(header),
        transactions,
    })
}

pub(super) fn genesis() -> Arc<Block> {
    zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES
        .zcash_deserialize_into()
        .expect("mainnet genesis test vector deserializes")
}

pub(super) fn commit(state: &mut FinalizedState, block: &Arc<Block>) {
    state
        .commit_finalized_direct(
            CheckpointVerifiedBlock::from(block.clone()).into(),
            None,
            "PQ coin tests",
        )
        .expect("committing a test block succeeds");
}

/// Blocks that create, spend and re-create PQ coins, above a height 1 coinbase.
struct PqChain {
    blocks: Vec<Arc<Block>>,
    /// Height 2: one legacy output, then one PQ output at index 1.
    mixed: Arc<Transaction>,
    /// Height 3: creates a PQ coin.
    creator: Arc<Transaction>,
    /// Height 3: spends `creator`'s PQ coin, with a PQ input only.
    same_block_spender: Arc<Transaction>,
    /// Height 4: spends `mixed`'s PQ coin, with a PQ input only, and creates a legacy and a PQ
    /// coin.
    spender: Arc<Transaction>,
}

fn pq_chain() -> PqChain {
    let genesis = genesis();
    let coinbase1 = coinbase_tx(Height(1), 50_000);
    let block1 = child_block(&genesis, vec![coinbase1.clone()]);

    let mixed = Arc::new(v7_transaction(
        vec![legacy_input(outpoint(&coinbase1, 0))],
        vec![Output::new(amount(10_000), address().script())],
        Vec::new(),
        vec![pq_output(20_000, 1)],
    ));
    let block2 = child_block(&block1, vec![coinbase_tx(Height(2), 1), mixed.clone()]);

    let creator = Arc::new(v7_transaction(
        vec![legacy_input(outpoint(&mixed, 0))],
        Vec::new(),
        Vec::new(),
        vec![pq_output(9_000, 2)],
    ));
    let same_block_spender = Arc::new(v7_transaction(
        Vec::new(),
        vec![Output::new(amount(8_000), address().script())],
        vec![pq_input(outpoint(&creator, 0))],
        Vec::new(),
    ));
    let block3 = child_block(
        &block2,
        vec![
            coinbase_tx(Height(3), 1),
            creator.clone(),
            same_block_spender.clone(),
        ],
    );

    let spender = Arc::new(v7_transaction(
        Vec::new(),
        vec![Output::new(amount(5_000), address().script())],
        vec![pq_input(outpoint(&mixed, 1))],
        vec![pq_output(14_000, 3)],
    ));
    let block4 = child_block(&block3, vec![coinbase_tx(Height(4), 1), spender.clone()]);

    PqChain {
        blocks: vec![genesis, block1, block2, block3, block4],
        mixed,
        creator,
        same_block_spender,
        spender,
    }
}

/// The block commit path stores PQ coins with their kind, and later blocks spend them, including
/// a spend in the block that creates the coin.
#[test]
fn finalized_pq_coins_are_stored_and_spent_by_kind() {
    let _init_guard = zebra_test::init();

    let chain = pq_chain();
    let mixed_pq = outpoint(&chain.mixed, 1);
    let mut state =
        FinalizedState::new(&Config::ephemeral(), &Network::Mainnet).expect("state opens");

    for block in &chain.blocks[..3] {
        commit(&mut state, block);
    }
    let legacy = state
        .db
        .utxo(&outpoint(&chain.mixed, 0))
        .expect("the legacy coin is unspent");
    assert!(!legacy.utxo.is_pq());
    assert_eq!(
        state
            .db
            .utxo(&mixed_pq)
            .expect("the PQ coin is unspent")
            .utxo,
        transparent::Utxo::new_pq(pq_output(20_000, 1), Height(2), false)
    );

    commit(&mut state, &chain.blocks[3]);
    assert!(
        state.db.utxo(&outpoint(&chain.creator, 0)).is_none(),
        "a later transaction in the same block spent the PQ coin"
    );
    assert!(state
        .db
        .utxo(&outpoint(&chain.same_block_spender, 0))
        .is_some());

    commit(&mut state, &chain.blocks[4]);
    assert!(state.db.utxo(&mixed_pq).is_none(), "the PQ input spent it");
    let new_legacy = state
        .db
        .utxo(&outpoint(&chain.spender, 0))
        .expect("created");
    assert!(!new_legacy.utxo.is_pq());
    let new_pq = state
        .db
        .utxo(&outpoint(&chain.spender, 1))
        .expect("created");
    assert_eq!(new_pq.utxo.pq_output(), Some(pq_output(14_000, 3)));

    // The transparent pool holds the unspent coins of both kinds: three 1-zatoshi coinbase
    // coins, two legacy coins and one PQ coin.
    assert_eq!(
        state.db.finalized_value_pool().transparent_amount(),
        amount(3 + 8_000 + 5_000 + 14_000)
    );

    // The spent coins of a finalized block are rebuilt from their parent transactions with their
    // kind.
    let spent_by = |height: u32| {
        read::spent_outputs_for_block::<Arc<Chain>>(None, &state.db, Height(height).into())
            .expect("the block reads")
            .expect("the block exists")
    };
    assert_eq!(
        spent_by(4),
        HashMap::from([(
            mixed_pq,
            transparent::Utxo::new_pq(pq_output(20_000, 1), Height(2), false)
        )])
    );
    assert_eq!(
        spent_by(3)[&outpoint(&chain.creator, 0)],
        transparent::Utxo::new_pq(pq_output(9_000, 2), Height(3), false)
    );
}

/// The finalized write path refuses a spend of the wrong coin kind, as the contextual checks do,
/// so a checkpointed block can't spend a coin with an input of the other kind.
#[test]
fn finalized_writes_refuse_spends_of_the_wrong_coin_kind() {
    let _init_guard = zebra_test::init();

    let chain = pq_chain();
    let legacy_coin = outpoint(&chain.mixed, 0);
    let pq_coin = outpoint(&chain.mixed, 1);

    for (spend, pq_input_spends, legacy_input_spends) in [
        // A legacy input names the PQ coin.
        (pq_coin, Vec::new(), vec![legacy_input(pq_coin)]),
        // A PQ input names the legacy coin.
        (legacy_coin, vec![self::pq_input(legacy_coin)], Vec::new()),
    ] {
        let mut state =
            FinalizedState::new(&Config::ephemeral(), &Network::Mainnet).expect("state opens");
        for block in &chain.blocks[..3] {
            commit(&mut state, block);
        }

        let pq_input = !pq_input_spends.is_empty();
        let mismatched = Arc::new(v7_transaction(
            legacy_input_spends,
            vec![Output::new(amount(1_000), address().script())],
            pq_input_spends,
            Vec::new(),
        ));
        let block = child_block(
            &chain.blocks[2],
            vec![coinbase_tx(Height(3), 1), mismatched],
        );

        let error = state
            .commit_finalized_direct(
                CheckpointVerifiedBlock::from(block).into(),
                None,
                "PQ coin tests",
            )
            .expect_err("a spend of the wrong coin kind is refused");
        assert!(
            matches!(
                error.inner(),
                CommitBlockError::ValidateContextError(error)
                    if **error == ValidateContextError::TransparentSpendKindMismatch {
                        outpoint: spend,
                        pq_input,
                    }
            ),
            "unexpected error: {error:?}"
        );
        assert!(
            state.db.utxo(&spend).is_some(),
            "the refused block leaves the coin unspent"
        );
    }
}

/// Rebuilding the spender index finds spends by PQ inputs, including in transactions with no
/// legacy input.
#[cfg(feature = "indexer")]
#[test]
fn spender_index_rebuild_indexes_pq_inputs() {
    use crate::service::finalized_state::{
        disk_format::upgrade::track_tx_locs_by_spends, OutputLocation, TransactionLocation,
    };

    let _init_guard = zebra_test::init();

    let chain = pq_chain();
    let mut state =
        FinalizedState::new(&Config::ephemeral(), &Network::Mainnet).expect("state opens");
    for block in &chain.blocks {
        commit(&mut state, block);
    }

    let spender_of = |spent: OutPoint| state.db.spending_transaction_hash(&spent.into());
    let expected = [
        (outpoint(&chain.mixed, 1), chain.spender.hash()),
        (outpoint(&chain.creator, 0), chain.same_block_spender.hash()),
    ];
    for (spent, spender) in expected {
        assert_eq!(
            spender_of(spent),
            Some(spender),
            "the block write indexes it"
        );
    }

    state
        .db
        .tx_loc_by_spent_output_loc_cf()
        .new_batch_for_writing()
        .zs_delete_range(
            &OutputLocation::from_output_index(TransactionLocation::MIN, 0),
            &OutputLocation::from_output_index(TransactionLocation::MAX, u32::MAX),
        )
        .write_batch()
        .expect("deleting the spender index succeeds");
    for (spent, _) in expected {
        assert_eq!(spender_of(spent), None);
    }

    let (_cancel_sender, cancel_receiver) = crossbeam_channel::bounded(1);
    track_tx_locs_by_spends::run(Height(4), &state.db, &cancel_receiver)
        .expect("the rebuild is not cancelled");
    for (spent, spender) in expected {
        assert_eq!(spender_of(spent), Some(spender), "the rebuild indexes it");
    }
}

/// A coinbase PQ coin matures after `MIN_TRANSPARENT_COINBASE_MATURITY` blocks, like a legacy
/// coinbase coin.
#[test]
fn coinbase_pq_coins_mature_after_100_blocks() {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let genesis = genesis();

    // The state marks the coins of a block's first transaction as coinbase coins. This V7
    // coinbase transaction states its height in its coinbase bundle, and pays a PQ output.
    let nu8_network = Network::new_regtest(
        ConfiguredActivationHeights {
            nu8: Some(1),
            ..Default::default()
        }
        .into(),
    );
    let coinbase = Arc::new(
        Transaction::test_v7_coinbase_with_pq_outputs(
            &nu8_network,
            Height(1),
            Vec::new(),
            vec![pq_output(5_000, 4)],
        )
        .expect("a coinbase transaction with a PQ output builds"),
    );
    let block1 = child_block(&genesis, vec![coinbase.clone()]);

    let mut state = FinalizedState::new(&Config::ephemeral(), &network).expect("state opens");
    commit(&mut state, &genesis);
    commit(&mut state, &block1);

    let coin = outpoint(&coinbase, 0);
    let stored = state.db.utxo(&coin).expect("unspent").utxo;
    assert!(stored.is_pq());
    assert!(stored.from_coinbase);

    // The spend has no transparent outputs, so only maturity limits it.
    let parent_chain = Chain::new(
        &network,
        Height(1),
        NoteCommitmentTrees::default(),
        Default::default(),
        ValueBalance::zero(),
    );
    let spend_at = |height: Height| {
        let spender = Arc::new(v7_transaction(
            Vec::new(),
            Vec::new(),
            vec![pq_input(coin)],
            Vec::new(),
        ));
        let block = child_block(&block1, vec![coinbase_tx(height, 1), spender]);

        check::utxo::transparent_spend(
            &SemanticallyVerifiedBlock::from(block),
            &parent_chain,
            &parent_chain.spent_utxos,
            &state.db,
        )
    };

    assert!(matches!(
        spend_at(Height(1 + 99)),
        Err(ValidateContextError::ImmatureTransparentCoinbaseSpend {
            min_spend_height: Height(101),
            ..
        })
    ));
    assert!(spend_at(Height(1 + 100)).is_ok());
}

/// A node that runs the v30 format reuses a v29 database: it moves the database directory,
/// creates the PQ key balance column family, and leaves every existing UTXO row as it is. New PQ
/// coins then get rows with the top bit of their value set, and key balances.
#[tokio::test]
async fn v29_cache_is_reused_without_rewriting_utxo_rows() {
    use std::time::Duration;

    use semver::Version;
    use tokio::time::{sleep, timeout};

    use crate::{
        config::check_and_delete_old_state_databases,
        constants::STATE_DATABASE_KIND,
        service::finalized_state::{
            disk_db::DiskDb,
            disk_format::{IntoDisk, RawBytes},
            zebra_db::transparent::BALANCE_BY_PQ_KEY,
            ReadDisk, STATE_COLUMN_FAMILIES_IN_CODE,
        },
    };

    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let chain = pq_chain();
    let cache = tempfile::tempdir().expect("temporary directory");
    let mut config = Config {
        cache_dir: cache.path().to_path_buf(),
        delete_old_database: true,
        ..Config::default()
    };
    let utxo_rows = |db: &ZebraDb| -> std::collections::BTreeMap<RawBytes, RawBytes> {
        let cf = db
            .cf_handle("utxo_by_out_loc")
            .expect("column family exists");
        db.zs_items_in_range_ordered(&cf, ..)
    };

    // Write a v29 database. A v29 node stores only legacy coins.
    let old_version = Version::new(29, 0, 0);
    let old_path = config.db_path(STATE_DATABASE_KIND, old_version.major, &network);
    let mut state = FinalizedState {
        db: ZebraDb::new(
            &config,
            STATE_DATABASE_KIND,
            &old_version,
            &network,
            true,
            STATE_COLUMN_FAMILIES_IN_CODE
                .iter()
                .map(ToString::to_string),
            false,
        )
        .expect("the v29 database opens"),
        debug_stop_at_height: None,
    };
    state
        .db
        .update_format_version_on_disk(&old_version)
        .expect("the version file is written");
    state.db.mark_finished_format_upgrades();
    for block in &chain.blocks[..2] {
        commit(&mut state, block);
    }
    let legacy_rows = utxo_rows(&state.db);
    assert!(!legacy_rows.is_empty());
    let expected_tip_hash = state.db.finalized_tip_hash();
    drop(state);

    // A v29 database has no PQ key balance column family. Opening it with the column families of
    // this version created one, so drop it, as a v29 node never wrote it.
    let rocksdb_opts = DiskDb::options();
    let column_families =
        rocksdb::DB::list_cf(&rocksdb_opts, &old_path).expect("the v29 column families list");
    let mut raw_db = rocksdb::DB::open_cf(&rocksdb_opts, &old_path, column_families)
        .expect("the closed v29 database opens");
    raw_db
        .drop_cf(BALANCE_BY_PQ_KEY)
        .expect("the PQ key balance column family drops");
    drop(raw_db);
    assert!(
        !rocksdb::DB::list_cf(&rocksdb_opts, &old_path)
            .expect("the v29 column families list")
            .iter()
            .any(|name| name == BALANCE_BY_PQ_KEY),
        "the v29 fixture has no PQ key balance column family",
    );

    // Startup cleanup must not remove the cache before the upgrade can reuse it.
    timeout(
        Duration::from_secs(30),
        check_and_delete_old_state_databases(&config, &network),
    )
    .await
    .expect("cleanup finishes")
    .expect("cleanup succeeds");
    assert!(
        old_path.exists(),
        "cleanup must protect a reusable v29 cache"
    );

    config.delete_old_database = false;
    let mut state = FinalizedState::new(&config, &network).expect("the v30 state opens");
    timeout(Duration::from_secs(30), async {
        while !state.db.finished_format_upgrades() {
            state.db.check_for_panics();
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the format upgrade finishes");
    assert_eq!(
        state
            .db
            .format_version_on_disk()
            .expect("the version file reads")
            .expect("the version file exists")
            .major,
        30,
    );
    assert!(!old_path.exists(), "reuse moves the v29 cache");
    assert_eq!(state.db.finalized_tip_hash(), expected_tip_hash);

    // No migration rewrote a legacy row, and the rows read back as legacy coins.
    assert_eq!(utxo_rows(&state.db), legacy_rows);
    let legacy = state
        .db
        .utxo(&outpoint(&chain.blocks[1].transactions[0], 0))
        .expect("the coinbase coin is unspent");
    assert!(!legacy.utxo.is_pq());

    // The reused database stores new PQ coins with the top bit of their value set.
    for block in &chain.blocks[2..] {
        commit(&mut state, block);
    }
    let pq_coin = outpoint(&chain.spender, 1);
    let location = state
        .db
        .output_location(&pq_coin)
        .expect("the PQ coin has a location");
    let raw = utxo_rows(&state.db)
        .remove(&RawBytes::new_raw_bytes(location.as_bytes().to_vec()))
        .expect("the PQ coin has a row")
        .raw_bytes()
        .clone();
    assert_eq!(raw.len(), 8 + transparent::PQ_LOOKUP_KEY_BYTES);
    let value = u64::from_le_bytes(raw[..8].try_into().expect("eight bytes"));
    assert_eq!(value, 14_000 | (1 << 63));
    assert_eq!(
        state.db.utxo(&pq_coin).expect("unspent").utxo.pq_output(),
        Some(pq_output(14_000, 3))
    );

    // The reopened database created the column family, and indexes the new coin's key.
    let (balance, received) = state
        .db
        .pq_key_balance(&pq_output(14_000, 3).lock)
        .expect("the PQ coin's key has a balance");
    assert_eq!(balance, amount(14_000));
    assert_eq!(received, 14_000);
}
