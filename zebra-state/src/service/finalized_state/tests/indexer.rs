//! Fast deterministic tests for the `indexer` spend-index feature and its disk format upgrades.

use std::sync::Arc;

use zebra_chain::{block::Block, parameters::Network, serialization::ZcashDeserializeInto};

use crate::{service::finalized_state::FinalizedState, CheckpointVerifiedBlock, Config};

fn new_mainnet_state_with_genesis() -> (FinalizedState, Arc<Block>) {
    let network = Network::Mainnet;
    let genesis: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES
        .zcash_deserialize_into()
        .expect("mainnet genesis block deserializes");
    let mut state = FinalizedState::new(&Config::ephemeral(), &network)
        .expect("opening an ephemeral finalized state should succeed");
    state
        .commit_finalized_direct(
            CheckpointVerifiedBlock::from(genesis.clone()).into(),
            None,
            "indexer test genesis",
        )
        .expect("committing mainnet genesis should succeed");

    (state, genesis)
}

#[cfg(feature = "indexer")]
mod with_indexer {
    use std::{collections::HashMap, sync::Arc};

    use zebra_chain::{
        amount::{Amount, DeferredPoolBalanceChange, NonNegative},
        block::{Block, Height},
        parallel::tree::NoteCommitmentTrees,
        parameters::{Network, NetworkKind},
        transaction::{self, LockTime, Transaction},
        transparent::{self, Address, Input, OutPoint, Output, Script},
        value_balance::ValueBalance,
    };

    use super::new_mainnet_state_with_genesis;
    use crate::{
        arbitrary::Prepare,
        service::{
            finalized_state::disk_format::upgrade::track_tx_locs_by_spends, init_read_only,
            non_finalized_state::Chain, read, tests::write_empty_state,
        },
        state_database_format_version_in_code, write_state_database_format_version_to_disk,
        CheckpointVerifiedBlock, Config, ContextuallyVerifiedBlock, StateInitError,
    };

    struct SyntheticSpendBlock {
        block: Arc<Block>,
        spent_outpoint: OutPoint,
        unspent_outpoint: OutPoint,
        spending_tx_hash: transaction::Hash,
        spent_utxos: HashMap<OutPoint, transparent::OrderedUtxo>,
    }

    fn build_spending_block(height: Height, parent: &Block) -> SyntheticSpendBlock {
        let address = Address::from_script_hash(NetworkKind::Mainnet, [0x24; 20]);
        let coinbase_value =
            Amount::<NonNegative>::try_from(100).expect("100 zatoshis fits in Amount");
        let spent_output = Output::new(coinbase_value, address.script());

        let coinbase = Arc::new(Transaction::test_v1(
            vec![Input::Coinbase {
                height,
                data: vec![0],
                sequence: u32::MAX,
            }],
            vec![spent_output.clone()],
            LockTime::unlocked(),
        ));
        let spent_outpoint = OutPoint {
            hash: coinbase.hash(),
            index: 0,
        };

        let unspent_value =
            Amount::<NonNegative>::try_from(90).expect("90 zatoshis fits in Amount");
        let spending_tx = Arc::new(Transaction::test_v1(
            vec![Input::PrevOut {
                outpoint: spent_outpoint,
                unlock_script: Script::new(&[]),
                sequence: u32::MAX,
            }],
            vec![Output::new(unspent_value, address.script())],
            LockTime::unlocked(),
        ));
        let spending_tx_hash = spending_tx.hash();
        let unspent_outpoint = OutPoint {
            hash: spending_tx_hash,
            index: 0,
        };

        let mut header = *parent.header;
        header.previous_block_hash = parent.hash();

        let block = Arc::new(Block {
            header: Arc::new(header),
            transactions: vec![coinbase, spending_tx],
        });

        let spent_utxos = HashMap::from([(
            spent_outpoint,
            transparent::OrderedUtxo::new(spent_output, height, 0),
        )]);

        SyntheticSpendBlock {
            block,
            spent_outpoint,
            unspent_outpoint,
            spending_tx_hash,
            spent_utxos,
        }
    }

    /// A read-only state must not open a database that was written without the spend index,
    /// because every spend would look unspent.
    #[test]
    fn read_only_open_without_the_spend_index_returns_error() {
        let _init_guard = zebra_test::init();

        let network = Network::Mainnet;
        let cache_dir = tempfile::tempdir().expect("creating a temporary directory should succeed");
        let config = Config {
            cache_dir: cache_dir.path().to_path_buf(),
            ephemeral: false,
            ..Config::default()
        };
        write_empty_state(&config, &network);

        init_read_only(config.clone(), &network).expect("a database with the index opens");

        // Zebra without the `indexer` feature doesn't write the build metadata.
        let mut version = state_database_format_version_in_code();
        version.build = semver::BuildMetadata::EMPTY;
        write_state_database_format_version_to_disk(&config, &version, &network)
            .expect("the version file is writable");

        match init_read_only(config, &network) {
            Err(StateInitError::ReadOnlySpendIndexNotFound { .. }) => {}
            Err(other) => panic!("expected ReadOnlySpendIndexNotFound, got: {other:?}"),
            Ok(_) => panic!("expected an error when the spend index is missing"),
        }
    }

    /// Opening an empty database that was created without the `indexer` feature has to mark it as
    /// indexed, because every block added from then on is.
    #[test]
    fn reopening_an_empty_database_marks_it_as_indexed() {
        let _init_guard = zebra_test::init();

        let network = Network::Mainnet;
        let cache_dir = tempfile::tempdir().expect("creating a temporary directory should succeed");
        let config = Config {
            cache_dir: cache_dir.path().to_path_buf(),
            ephemeral: false,
            ..Config::default()
        };
        write_empty_state(&config, &network);
        let mut version = state_database_format_version_in_code();
        version.build = semver::BuildMetadata::EMPTY;
        write_state_database_format_version_to_disk(&config, &version, &network)
            .expect("the version file is writable");

        // Reopens the database, and waits for the startup format task.
        write_empty_state(&config, &network);

        init_read_only(config, &network).expect("the reopened database is marked as indexed");
    }

    #[test]
    fn finalized_spend_index_tracks_and_resolves_spending_tx_id() {
        let _init_guard = zebra_test::init();

        let (mut state, genesis) = new_mainnet_state_with_genesis();
        let synth = build_spending_block(Height(1), &genesis);

        state
            .commit_finalized_direct(
                CheckpointVerifiedBlock::from(synth.block).into(),
                None,
                "indexer test spending block",
            )
            .expect("committing spending block should succeed");

        assert_eq!(
            state
                .db
                .spending_transaction_hash(&synth.spent_outpoint.into()),
            Some(synth.spending_tx_hash)
        );
        assert_eq!(
            read::spending_transaction_hash::<Arc<Chain>>(
                None,
                &state.db,
                synth.spent_outpoint.into(),
            ),
            Some(synth.spending_tx_hash)
        );
        assert_eq!(
            state
                .db
                .spending_transaction_hash(&synth.unspent_outpoint.into()),
            None
        );
    }

    #[test]
    fn track_tx_locs_by_spends_backfills_missing_finalized_indexes() {
        let _init_guard = zebra_test::init();

        let (mut state, genesis) = new_mainnet_state_with_genesis();
        let synth = build_spending_block(Height(1), &genesis);

        state
            .commit_finalized_direct(
                CheckpointVerifiedBlock::from(synth.block).into(),
                None,
                "indexer backfill test block",
            )
            .expect("committing spending block should succeed");

        let spent_output_loc = state
            .db
            .output_location(&synth.spent_outpoint)
            .expect("spent outpoint should have an output location");

        state
            .db
            .tx_loc_by_spent_output_loc_cf()
            .new_batch_for_writing()
            .zs_delete(&spent_output_loc)
            .write_batch()
            .expect("deleting spend index entry should succeed");

        assert_eq!(
            state
                .db
                .spending_transaction_hash(&synth.spent_outpoint.into()),
            None
        );

        let (_cancel_tx, cancel_rx) = crossbeam_channel::bounded(1);
        track_tx_locs_by_spends::run(Height(1), &state.db, &cancel_rx)
            .expect("backfill upgrade should succeed");

        assert_eq!(
            state
                .db
                .spending_transaction_hash(&synth.spent_outpoint.into()),
            Some(synth.spending_tx_hash)
        );

        // Running the backfill again should be idempotent.
        track_tx_locs_by_spends::run(Height(1), &state.db, &cancel_rx)
            .expect("second backfill upgrade should succeed");

        assert_eq!(
            state
                .db
                .spending_transaction_hash(&synth.spent_outpoint.into()),
            Some(synth.spending_tx_hash)
        );
    }

    #[test]
    fn non_finalized_chain_resolves_spending_tx_id() {
        let _init_guard = zebra_test::init();

        let (state, genesis) = new_mainnet_state_with_genesis();
        let synth = build_spending_block(Height(1), &genesis);

        let (contextual, _fees) = ContextuallyVerifiedBlock::with_block_spent_utxos_and_fees(
            synth.block.prepare(),
            synth.spent_utxos,
            DeferredPoolBalanceChange::zero(),
            &Network::Mainnet,
            ValueBalance::zero(),
        )
        .expect("synthetic block should pass contextual verification");

        let chain = Arc::new(
            Chain::new(
                &Network::Mainnet,
                Height(0),
                NoteCommitmentTrees::default(),
                Default::default(),
                ValueBalance::fake_populated_pool(),
            )
            .push(contextual)
            .expect("pushing synthetic block onto non-finalized chain should succeed"),
        );

        assert_eq!(
            read::spending_transaction_hash(
                Some(chain.clone()),
                &state.db,
                synth.spent_outpoint.into(),
            ),
            Some(synth.spending_tx_hash)
        );
        assert_eq!(
            read::spending_transaction_hash(Some(chain), &state.db, synth.unspent_outpoint.into(),),
            None
        );
    }
}

#[cfg(not(feature = "indexer"))]
mod without_indexer {
    use zebra_chain::{block::Height, parameters::Network};

    use super::new_mainnet_state_with_genesis;
    use crate::{
        service::{
            finalized_state::disk_format::upgrade::drop_tx_locs_by_spends, tests::write_empty_state,
        },
        state_database_format_version_in_code, state_database_format_version_on_disk,
        write_state_database_format_version_to_disk, Config, OutputLocation, TransactionLocation,
    };

    /// Opening an empty database that was created with the `indexer` feature has to remove its index
    /// marker, because the blocks added from then on aren't indexed.
    #[test]
    fn reopening_an_empty_database_unmarks_it_as_indexed() {
        let _init_guard = zebra_test::init();

        let network = Network::Mainnet;
        let cache_dir = tempfile::tempdir().expect("creating a temporary directory should succeed");
        let config = Config {
            cache_dir: cache_dir.path().to_path_buf(),
            ephemeral: false,
            ..Config::default()
        };
        write_empty_state(&config, &network);
        let mut version = state_database_format_version_in_code();
        version.build = semver::BuildMetadata::new("indexer").expect("valid build metadata");
        write_state_database_format_version_to_disk(&config, &version, &network)
            .expect("the version file is writable");

        // Reopens the database, and waits for the startup format task.
        write_empty_state(&config, &network);

        assert_eq!(
            state_database_format_version_on_disk(&config, &network)
                .expect("the version file is readable"),
            Some(state_database_format_version_in_code()),
        );
    }

    #[test]
    fn drop_tx_locs_by_spends_clears_outpoint_spend_indexes() {
        let _init_guard = zebra_test::init();

        let (state, _genesis) = new_mainnet_state_with_genesis();
        let sentinel_out_loc = OutputLocation::from_usize(Height(0), 0, 0);
        let sentinel_tx_loc = TransactionLocation::from_usize(Height(1), 1);

        state
            .db
            .tx_loc_by_spent_output_loc_cf()
            .new_batch_for_writing()
            .zs_insert(&sentinel_out_loc, &sentinel_tx_loc)
            .write_batch()
            .expect("inserting sentinel spend index entry should succeed");

        assert!(!state.db.tx_loc_by_spent_output_loc_cf().zs_is_empty());

        let (_cancel_tx, cancel_rx) = crossbeam_channel::bounded(1);
        drop_tx_locs_by_spends::run(Height(0), &state.db, &cancel_rx)
            .expect("drop_tx_locs_by_spends should succeed");

        assert!(state.db.tx_loc_by_spent_output_loc_cf().zs_is_empty());
    }
}
