//! Tests for the check of the finalized blocks against the shielded pool freezes.

use std::sync::Arc;

use zebra_chain::{
    amount::{Amount, NegativeAllowed},
    block::{Block, Height},
    parameters::{
        checkpoint::list::CheckpointList, FreezeHeightSource, Network, ShieldedPoolFreezes,
    },
    serialization::ZcashDeserializeInto,
    shielded_pool::ShieldedPool::{Orchard, Sapling},
    transaction::{arbitrary::v5_transactions, LockTime, Transaction},
};

use crate::{
    service::finalized_state::FinalizedState, tests::FakeChainHelper, CheckpointVerifiedBlock,
    Config,
};

use super::*;

/// The height of the last Mainnet test block that the test chains use.
const LAST_VECTOR_HEIGHT: u32 = 10;

/// Returns a finalized state with the Mainnet test blocks up to [`LAST_VECTOR_HEIGHT`], then fake
/// blocks up to `tip`. The coinbase transaction of a fake block at a height in `sapling` has a
/// Sapling output.
fn finalized_chain(tip: u32, sapling: &[u32]) -> FinalizedState {
    finalized_chain_with(tip, sapling, |_, _| None)
}

/// Returns the finalized state that [`finalized_chain`] does, where the fake block at each height
/// also has the transaction that `extra_transaction` returns for the state below it and its
/// height.
fn finalized_chain_with(
    tip: u32,
    sapling: &[u32],
    extra_transaction: impl Fn(&FinalizedState, u32) -> Option<Transaction>,
) -> FinalizedState {
    let network = Network::Mainnet;
    let mut state = FinalizedState::new(&Config::ephemeral(), &network)
        .expect("opening an ephemeral finalized state succeeds");

    let fixture = v5_transactions(network.block_iter())
        .find(|tx| tx.sapling_outputs().next().is_some())
        .expect("the Mainnet test vectors have a V5 Sapling output");
    let fixture_bundle = fixture
        .sapling_bundle()
        .expect("the fixture has a Sapling bundle");
    let sapling_bundle = sapling_crypto::Bundle::from_parts(
        Vec::new(),
        fixture_bundle.shielded_outputs()[..1].to_vec(),
        Amount::<NegativeAllowed>::zero()
            .try_into()
            .expect("zero is a valid balance"),
        *fixture_bundle.authorization(),
    );

    let mut parent: Option<Arc<Block>> = None;
    for height in 0..=tip {
        let block: Arc<Block> = match &parent {
            Some(parent) if height > LAST_VECTOR_HEIGHT => {
                // A fake child copies its parent's coinbase transaction, which is a V1
                // transaction in the test blocks. Its V4 copy can have a Sapling output.
                let mut block = Block::clone(&parent.make_fake_child());
                let coinbase = &block.transactions[0];
                let coinbase = Transaction::test_v4(
                    coinbase.inputs(),
                    coinbase.outputs(),
                    LockTime::unlocked(),
                    Height(0),
                )
                .with_sapling_bundle(
                    sapling
                        .contains(&height)
                        .then(|| sapling_bundle.clone())
                        .flatten(),
                );
                block.transactions[0] = Arc::new(coinbase);
                block
                    .transactions
                    .extend(extra_transaction(&state, height).map(Arc::new));
                Arc::new(block)
            }
            _ => network
                .block_map()
                .get(&height)
                .expect("the Mainnet test vectors have the block")
                .zcash_deserialize_into()
                .expect("the test vector is a valid block"),
        };
        state
            .commit_finalized_direct(
                CheckpointVerifiedBlock::from(block.clone()).into(),
                None,
                "test",
            )
            .expect("committing the test block succeeds");
        parent = Some(block);
    }

    state
}

/// Returns the Sapling pool frozen from `height`.
fn sapling_frozen_from(height: u32) -> ShieldedPoolFreezes {
    ShieldedPoolFreezes::default().with_configured_height(Sapling, Height(height))
}

/// Returns a checkpoint list with the genesis block, and the finalized blocks of `state` at
/// `heights`.
fn checkpoints(state: &FinalizedState, heights: &[u32]) -> CheckpointList {
    let hash = |height| {
        state
            .db
            .hash(Height(height))
            .expect("the checkpoint block is finalized")
    };
    let heights = std::iter::once(0).chain(heights.iter().copied().filter(|&height| height > 0));

    CheckpointList::from_list(heights.map(|height| (Height(height), hash(height))))
        .expect("the checkpoints are valid")
}

/// Returns the path of the check record of `state`.
fn record_path(state: &FinalizedState) -> PathBuf {
    state.db.path().join(CHECKED_FREEZES_FILE_NAME)
}

/// Returns the error for the Sapling component at `height`, frozen from `freeze_height`.
fn sapling_error(
    state: &FinalizedState,
    height: u32,
    freeze_height: u32,
) -> RejectedStoredBlockError {
    FrozenShieldedPoolBlockError {
        hash: state
            .db
            .hash(Height(height))
            .expect("the block is finalized"),
        height: Height(height),
        pool: Sapling,
        freeze: ShieldedPoolFreeze {
            height: Height(freeze_height),
            source: FreezeHeightSource::Configured,
        },
    }
    .into()
}

/// The check refuses the lowest finalized block at or above the freeze height that has a
/// component in the frozen pool, and doesn't record the check. It ignores the blocks below the
/// freeze height, and up to the last checkpoint.
#[test]
fn finalized_blocks_in_a_frozen_pool_are_refused() {
    let _init_guard = zebra_test::init();

    let state = finalized_chain(16, &[12, 14]);
    let check = |freeze_height, last_checkpoint| {
        check_finalized_blocks(
            &state.db,
            &sapling_frozen_from(freeze_height),
            &checkpoints(&state, &[last_checkpoint]),
        )
    };

    let error = check(11, 0).expect_err("block 12 is in the frozen pool");
    assert_eq!(error, sapling_error(&state, 12, 11));
    // Without a target config, `copy-state` copies into an ephemeral state that it deletes.
    assert!(
        error
            .to_string()
            .contains("--max-source-height 11 --target-config-path <new-config>"),
        "{error}"
    );
    assert!(!record_path(&state).exists());

    // Block 12 is below the freeze height, or at the last checkpoint.
    assert_eq!(check(13, 0), Err(sapling_error(&state, 14, 13)));
    assert_eq!(check(11, 12), Err(sapling_error(&state, 14, 11)));

    // Every block in the pool is below the freeze height, or at or below the last checkpoint.
    assert_eq!(check(15, 0), Ok(()));
    assert_eq!(check(11, 14), Ok(()));
    assert!(record_path(&state).exists());

    // Without a freeze, nothing is refused.
    assert_eq!(
        check_finalized_blocks(
            &state.db,
            &ShieldedPoolFreezes::default(),
            &checkpoints(&state, &[])
        ),
        Ok(())
    );
}

/// The check refuses the lowest finalized block at or above the note creation closure height of
/// the Sapling pool that has a Sapling output, and doesn't record the check. It ignores the blocks
/// below the closure height, and up to the last checkpoint. A lower closure height is checked from
/// the new height. Closing the Orchard pool accepts the Sapling outputs, and its recorded check
/// doesn't cover the Sapling pool.
#[test]
fn finalized_blocks_that_break_the_note_creation_closure_are_refused() {
    let _init_guard = zebra_test::init();

    let state = finalized_chain(16, &[12, 14]);
    let check = |pool, closure_height, last_checkpoint| {
        check_finalized_blocks(
            &state.db,
            &ShieldedPoolFreezes::default()
                .with_unchecked_note_creation_closure_height(pool, Height(closure_height)),
            &checkpoints(&state, &[last_checkpoint]),
        )
    };
    let recorded_heights = || {
        CheckedFreezes::read(&record_path(&state))
            .expect("the check wrote a record")
            .note_creation_closure_heights
    };
    let error = |height, closure_height| {
        RejectedStoredBlockError::from(NoteCreationClosedBlockError {
            hash: state
                .db
                .hash(Height(height))
                .expect("the block is finalized"),
            height: Height(height),
            pool: Sapling,
            closure_height: Height(closure_height),
        })
    };

    assert_eq!(check(Sapling, 11, 0), Err(error(12, 11)));
    assert!(!record_path(&state).exists());

    // Block 12 is below the closure height, or at the last checkpoint.
    assert_eq!(check(Sapling, 13, 0), Err(error(14, 13)));
    assert_eq!(check(Sapling, 11, 12), Err(error(14, 11)));

    // No block has Orchard pool actions, and the Sapling pool stays open.
    assert_eq!(check(Orchard, 11, 0), Ok(()));
    assert_eq!(
        recorded_heights(),
        NoteCreationClosureHeights {
            sapling: None,
            orchard: Some(Height(11)),
        }
    );

    // The recorded check of the Orchard pool doesn't cover the Sapling pool.
    assert_eq!(check(Sapling, 11, 0), Err(error(12, 11)));

    // Every block with a Sapling output is below the closure height.
    assert_eq!(check(Sapling, 15, 0), Ok(()));
    assert_eq!(
        recorded_heights(),
        NoteCreationClosureHeights {
            sapling: Some(Height(15)),
            orchard: None,
        }
    );

    // The recorded check doesn't cover a lower closure height.
    assert_eq!(check(Sapling, 13, 0), Err(error(14, 13)));
}

/// The check refuses the lowest finalized block at or above the note creation closure height of
/// the Orchard pool whose Orchard anchor is the root of a block from that height. It accepts the
/// anchors that are the root of a block below the closure height, and ignores the blocks up to
/// the last checkpoint.
#[test]
fn finalized_blocks_with_orchard_anchors_from_the_closure_are_refused() {
    use zebra_chain::transaction::arbitrary::fake_v5_orchard_spend_transaction;

    let _init_guard = zebra_test::init();

    // Each height with Orchard actions, and the height of the block whose root is their anchor.
    // No block changes the Orchard tree at height 13, so it has the root of height 12 there.
    let anchor_heights = [(11, 10), (12, 11), (14, 12), (15, 14), (16, 11)];
    let state = finalized_chain_with(16, &[], |state, height| {
        let (_, anchor_height) = anchor_heights
            .iter()
            .find(|(orchard_height, _)| *orchard_height == height)?;
        let anchor = state
            .db
            .orchard_tree_by_height(&Height(*anchor_height))
            .expect("the anchor's block is finalized")
            .root();

        Some(fake_v5_orchard_spend_transaction(height.into(), anchor))
    });
    let check = |closure_height, last_checkpoint| {
        check_finalized_blocks(
            &state.db,
            &ShieldedPoolFreezes::default()
                .with_unchecked_note_creation_closure_height(Orchard, Height(closure_height)),
            &checkpoints(&state, &[last_checkpoint]),
        )
    };
    let error = |height, closure_height| {
        RejectedStoredBlockError::from(NoteCreationClosedBlockError {
            hash: state
                .db
                .hash(Height(height))
                .expect("the block is finalized"),
            height: Height(height),
            pool: Orchard,
            closure_height: Height(closure_height),
        })
    };

    // The anchor of block 12 is the root of block 11, which is at the closure height.
    assert_eq!(check(11, 0), Err(error(12, 11)));
    assert!(!record_path(&state).exists());

    // Block 12 is at the last checkpoint, and the anchor of block 14 is the root of block 12.
    assert_eq!(check(11, 12), Err(error(14, 11)));
    assert_eq!(check(12, 0), Err(error(14, 12)));

    // The anchor of block 14 is the root of the last block below the closure height, and the
    // anchor of block 15 is the root of block 14.
    assert_eq!(check(13, 0), Err(error(15, 13)));
    assert_eq!(check(14, 0), Err(error(15, 14)));

    // The anchors of blocks 15 and 16 are the roots of blocks below the closure height.
    assert_eq!(check(15, 0), Ok(()));
    assert_eq!(check(16, 0), Ok(()));
}

/// The check skips only the blocks up to the highest checkpoint at or below the finalized tip,
/// and only when the finalized chain has that checkpoint's block. A checkpoint above the
/// finalized tip doesn't skip the blocks between the last stored checkpoint and the tip.
#[test]
fn checks_skip_only_the_blocks_that_a_stored_checkpoint_covers() {
    let _init_guard = zebra_test::init();

    let state = finalized_chain(16, &[12, 14]);
    let freezes = sapling_frozen_from(11);
    let above_tip = (Height(20), block::Hash([1; 32]));
    let check = |list: Vec<(Height, block::Hash)>| {
        let list = CheckpointList::from_list(list).expect("the checkpoints are valid");
        check_finalized_blocks(&state.db, &freezes, &list)
    };
    let stored = |height| {
        (
            Height(height),
            state
                .db
                .hash(Height(height))
                .expect("the block is finalized"),
        )
    };

    // The last checkpoint is above the tip, and block 13 is the last stored checkpoint.
    assert_eq!(
        check(vec![stored(0), stored(13), above_tip]),
        Err(sapling_error(&state, 14, 11))
    );

    // The only checkpoint below the tip is the genesis block.
    assert_eq!(
        check(vec![stored(0), above_tip]),
        Err(sapling_error(&state, 12, 11))
    );

    // The finalized chain doesn't have the block of the checkpoint at height 13.
    let other_block = (Height(13), stored(15).1);
    assert_eq!(
        check(vec![stored(0), other_block, above_tip]),
        Err(sapling_error(&state, 12, 11))
    );

    // Block 14 is the last stored checkpoint, so the blocks in the pool are skipped.
    assert_eq!(check(vec![stored(0), stored(14), above_tip]), Ok(()));
}

/// A check records the freeze heights and the finalized tip, and a later check with the same or a
/// higher freeze height only checks the blocks after that tip. A lower freeze height, an unset
/// one, or a tip that isn't in the finalized chain anymore makes the next check start from the
/// freeze height.
#[test]
fn checks_skip_the_blocks_that_a_previous_check_covered() {
    let _init_guard = zebra_test::init();

    let state = finalized_chain(16, &[14]);
    let path = record_path(&state);
    let tip = state.db.tip().expect("the state has blocks");
    let genesis_only = checkpoints(&state, &[]);
    let check =
        |freezes: &ShieldedPoolFreezes| check_finalized_blocks(&state.db, freezes, &genesis_only);
    let write_record = |tip: Option<(Height, block::Hash)>, sapling| {
        CheckedFreezes {
            tip,
            freeze_heights: ShieldedPoolFreezeHeights {
                sapling,
                ..Default::default()
            },
            note_creation_closure_heights: NoteCreationClosureHeights::default(),
        }
        .write(path.clone())
    };

    // Without a freeze, the record has the tip and no height.
    assert_eq!(check(&ShieldedPoolFreezes::default()), Ok(()));
    assert_eq!(
        CheckedFreezes::read(&path),
        Some(CheckedFreezes {
            tip: Some(tip),
            freeze_heights: ShieldedPoolFreezeHeights::default(),
            note_creation_closure_heights: NoteCreationClosureHeights::default(),
        })
    );

    // A record says that a check from height 13 covered the blocks up to the tip, so block 14 isn't
    // checked again from height 13, or from a higher height.
    write_record(Some(tip), Some(Height(13)));
    assert_eq!(check(&sapling_frozen_from(13)), Ok(()));
    assert_eq!(
        CheckedFreezes::read(&path),
        Some(CheckedFreezes::new(&sapling_frozen_from(13), Some(tip)))
    );
    assert_eq!(check(&sapling_frozen_from(14)), Ok(()));

    // A lower freeze height than the recorded one.
    write_record(Some(tip), Some(Height(15)));
    assert_eq!(
        check(&sapling_frozen_from(13)),
        Err(sapling_error(&state, 14, 13))
    );

    // A recorded tip that isn't in the finalized chain.
    let other_hash = state.db.hash(Height(15)).expect("the block is finalized");
    write_record(Some((tip.0, other_hash)), Some(Height(13)));
    assert_eq!(
        check(&sapling_frozen_from(13)),
        Err(sapling_error(&state, 14, 13))
    );

    // A recorded tip below block 14.
    let below = (
        Height(13),
        state.db.hash(Height(13)).expect("the block is finalized"),
    );
    write_record(Some(below), Some(Height(13)));
    assert_eq!(
        check(&sapling_frozen_from(13)),
        Err(sapling_error(&state, 14, 13))
    );

    // A check without the freeze records no height, so setting the height again checks the blocks
    // from it.
    write_record(Some(tip), Some(Height(13)));
    assert_eq!(check(&ShieldedPoolFreezes::default()), Ok(()));
    assert_eq!(
        check(&sapling_frozen_from(13)),
        Err(sapling_error(&state, 14, 13))
    );

    // A missing record, from a crash before the check finished.
    std::fs::remove_file(&path).expect("the record exists");
    assert_eq!(
        check(&sapling_frozen_from(13)),
        Err(sapling_error(&state, 14, 13))
    );

    // An invalid record.
    std::fs::write(&path, "tip_height = 16\n").expect("the record is writable");
    assert_eq!(
        check(&sapling_frozen_from(13)),
        Err(sapling_error(&state, 14, 13))
    );
}

/// The record is read back as written, and a record with a missing, unknown, repeated or invalid
/// field isn't read.
#[test]
fn check_records_round_trip() {
    let _init_guard = zebra_test::init();

    let hash: block::Hash = "00040fe8ec8471911baa1db1266ea15dd06b4a8a5c453883c000b031973dce08"
        .parse()
        .expect("the hash is valid");
    let records = [
        CheckedFreezes::default(),
        CheckedFreezes {
            tip: Some((Height(16), hash)),
            freeze_heights: ShieldedPoolFreezeHeights {
                sapling: Some(Height(13)),
                orchard: None,
                ironwood: Some(Height(20)),
            },
            note_creation_closure_heights: NoteCreationClosureHeights {
                sapling: Some(Height(15)),
                orchard: Some(Height(18)),
            },
        },
    ];
    for record in records {
        let contents = record.to_file_contents();
        assert_eq!(
            CheckedFreezes::from_file_contents(&contents),
            Some(record),
            "{contents}"
        );
    }

    let valid = format!("tip_height = 16\ntip_hash = \"{hash}\"\nsapling = 13\n");
    assert!(CheckedFreezes::from_file_contents(&valid).is_some());
    for invalid in [
        format!("tip_hash = \"{hash}\"\n"),
        "tip_height = 16\n".to_string(),
        format!("{valid}sprout = 1\n"),
        format!("{valid}sapling = 14\n"),
        format!("{valid}orchard = -1\n"),
        format!("{valid}ironwood_note_creation_closure = 14\n"),
        format!("{valid}sapling_note_creation_closure = 14\nsapling_note_creation_closure = 15\n"),
        format!("tip_height = 16\ntip_hash = {hash}\n"),
        "tip_height\n".to_string(),
    ] {
        assert_eq!(
            CheckedFreezes::from_file_contents(&invalid),
            None,
            "{invalid}"
        );
    }
}
