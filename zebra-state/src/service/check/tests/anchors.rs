//! Tests for whether cited anchors are checked properly.

use std::sync::Arc;

use zebra_chain::{
    amount::Amount,
    block::Block,
    primitives::{ed25519, x25519, Groth16Proof},
    sapling,
    serialization::{ZcashDeserialize, ZcashDeserializeInto, ZcashSerialize},
    sprout::{self, JoinSplit},
    transaction::{JoinSplitData, Transaction, UnminedTx},
};

use crate::{
    arbitrary::Prepare,
    service::{
        check::anchors::tx_anchors_refer_to_final_treestates,
        write::validate_and_commit_non_finalized,
    },
    tests::setup::{new_state_with_mainnet_genesis, transaction_v4_from_coinbase},
    DiskWriteBatch, SemanticallyVerifiedBlock, ValidateContextError,
};

// Sprout

/// Check that, when primed with the first blocks that contain Sprout anchors, a
/// Sprout Spend's referenced anchor is validated.
#[test]
fn check_sprout_anchors() {
    let _init_guard = zebra_test::init();

    let (finalized_state, mut non_finalized_state, _genesis) = new_state_with_mainnet_genesis();

    // Delete the empty anchor from the database
    let mut batch = DiskWriteBatch::new();
    batch.delete_sprout_anchor(
        &finalized_state,
        &sprout::tree::NoteCommitmentTree::default().root(),
    );
    finalized_state
        .write_batch(batch)
        .expect("unexpected I/O error");

    // Create a block at height 1.
    let block_1 = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into::<Block>()
        .expect("block should deserialize");

    // Create a block just before the first Sprout anchors.
    let block_395 = zebra_test::vectors::BLOCK_MAINNET_395_BYTES
        .zcash_deserialize_into::<Block>()
        .expect("block should deserialize");

    // Add initial transactions to [`block_1`].
    let block_1 = prepare_sprout_block(block_1, block_395);

    // Create a block at height == 2 that references the Sprout note commitment tree state
    // from [`block_1`].
    let block_2 = zebra_test::vectors::BLOCK_MAINNET_2_BYTES
        .zcash_deserialize_into::<Block>()
        .expect("block should deserialize");

    // Exercise Sprout anchor checking with the first shielded transactions with
    // anchors.
    let block_396 = zebra_test::vectors::BLOCK_MAINNET_396_BYTES
        .zcash_deserialize_into::<Block>()
        .expect("block should deserialize");

    // Add the transactions with the first anchors to [`block_2`].
    let block_2 = prepare_sprout_block(block_2, block_396);

    let unmined_txs: Vec<_> = block_2
        .block
        .transactions
        .iter()
        .map(UnminedTx::from)
        .collect();

    let check_unmined_tx_anchors_result = unmined_txs.iter().try_for_each(|unmined_tx| {
        tx_anchors_refer_to_final_treestates(
            &finalized_state.db,
            non_finalized_state.best_chain(),
            unmined_tx,
            None,
        )
    });

    assert!(
        matches!(
            check_unmined_tx_anchors_result,
            Err(ValidateContextError::UnknownSproutAnchor { .. }),
        ),
        "unexpected result: {check_unmined_tx_anchors_result:?}",
    );

    // Validate and commit [`block_1`]. This will add an anchor referencing the
    // empty note commitment tree to the state.
    assert!(validate_and_commit_non_finalized(
        &finalized_state.db,
        &mut non_finalized_state,
        block_1
    )
    .is_ok());

    let check_unmined_tx_anchors_result = unmined_txs.iter().try_for_each(|unmined_tx| {
        tx_anchors_refer_to_final_treestates(
            &finalized_state.db,
            non_finalized_state.best_chain(),
            unmined_tx,
            None,
        )
    });

    assert!(check_unmined_tx_anchors_result.is_ok());

    // Validate and commit [`block_2`]. This will also check the anchors.
    assert_eq!(
        validate_and_commit_non_finalized(&finalized_state.db, &mut non_finalized_state, block_2),
        Ok(())
    );
}

fn prepare_sprout_block(
    mut block_to_prepare: Block,
    reference_block: Block,
) -> SemanticallyVerifiedBlock {
    // Convert the coinbase transaction to a version that the non-finalized state will accept.
    block_to_prepare.transactions[0] =
        transaction_v4_from_coinbase(&block_to_prepare.transactions[0]).into();

    reference_block
        .transactions
        .into_iter()
        .filter(|tx| tx.has_sprout_joinsplit_data())
        .for_each(|tx| {
            // Extract joinsplit descriptions from the V2 transaction using the new API.
            // These are known V2 transactions with BCTV14 proofs.
            let joinsplit_descs: Vec<_> = tx.sprout_joinsplit_descriptions().collect();
            let pub_key = tx
                .sprout_joinsplit_pub_key()
                .expect("V2 transactions with joinsplit data must have a pub key");

            // Build new JoinSplit<Groth16Proof> values from the JsDescriptions,
            // changing the proof to Groth16 and zeroing the value balance for semantic validation.
            let new_joinsplits: Vec<JoinSplit<Groth16Proof>> = joinsplit_descs
                .iter()
                .map(|js| {
                    let anchor = sprout::tree::Root::from(js.anchor());
                    let raw_nullifiers = js.nullifiers();
                    let nullifiers = [
                        sprout::note::Nullifier::from(raw_nullifiers[0]),
                        sprout::note::Nullifier::from(raw_nullifiers[1]),
                    ];
                    let raw_commitments = js.commitments();
                    let commitments = [
                        sprout::commitment::NoteCommitment::from(raw_commitments[0]),
                        sprout::commitment::NoteCommitment::from(raw_commitments[1]),
                    ];
                    let raw_seed = js.random_seed();
                    let random_seed = sprout::RandomSeed::from(*raw_seed);
                    let raw_macs = js.macs();
                    let vmacs = [
                        sprout::note::Mac::from(raw_macs[0]),
                        sprout::note::Mac::from(raw_macs[1]),
                    ];
                    JoinSplit {
                        vpub_old: Amount::zero(),
                        vpub_new: Amount::zero(),
                        anchor,
                        nullifiers,
                        commitments,
                        ephemeral_key: x25519::PublicKey::from([0u8; 32]),
                        random_seed,
                        vmacs,
                        zkproof: Groth16Proof::from([0; 192]),
                        enc_ciphertexts: [
                            sprout::note::EncryptedNote([0u8; 601]),
                            sprout::note::EncryptedNote([0u8; 601]),
                        ],
                    }
                })
                .collect();

            let joinsplit_data = new_joinsplits
                .split_first()
                .map(|(first, rest)| JoinSplitData {
                    first: first.clone(),
                    rest: rest.to_vec(),
                    pub_key,
                    sig: ed25519::Signature::from_bytes(&[0u8; 64]),
                });

            // Build a V4 transaction with the adjusted joinsplit data.
            let new_tx = build_v4_tx_with_joinsplit_data(joinsplit_data);

            // Add the new adjusted transaction to [`block_to_prepare`].
            block_to_prepare.transactions.push(Arc::new(new_tx));
        });

    Arc::new(block_to_prepare).prepare()
}

/// Build a V4 (Sapling) transaction containing the given sprout joinsplit data.
/// Transparent inputs/outputs and sapling shielded data are empty.
fn build_v4_tx_with_joinsplit_data(
    joinsplit_data: Option<JoinSplitData<Groth16Proof>>,
) -> Transaction {
    Transaction::test_v4_with_joinsplit_data(joinsplit_data.as_ref())
}

/// Build a V4 transaction with the same sapling shielded data as `tx`,
/// but with `valueBalanceSapling` set to zero (to pass chain value pool checks).
///
/// Serializes `tx`, patches the valueBalanceSapling field to 0, then deserializes.
fn build_v4_tx_with_sapling_data_zero_balance(tx: &Transaction) -> Transaction {
    // Serialize the transaction to bytes.
    let mut tx_bytes = tx
        .zcash_serialize_to_vec()
        .expect("transaction serialization should succeed");

    // Parse past the V4 header (4 bytes nVersion + 4 bytes nVersionGroupId).
    let mut pos = 8usize;

    // Parse and skip transparent inputs.
    let n_inputs = parse_compact_size_bytes(&tx_bytes, &mut pos);
    for _ in 0..n_inputs {
        // Each TxIn: outpoint (36 bytes) + scriptSig (compact_size + bytes) + sequence (4 bytes)
        pos += 36; // outpoint
        let script_len = parse_compact_size_bytes(&tx_bytes, &mut pos);
        pos += script_len as usize + 4; // script + sequence
    }

    // Parse and skip transparent outputs.
    let n_outputs = parse_compact_size_bytes(&tx_bytes, &mut pos);
    for _ in 0..n_outputs {
        // Each TxOut: value (8 bytes) + scriptPubKey (compact_size + bytes)
        pos += 8; // value
        let script_len = parse_compact_size_bytes(&tx_bytes, &mut pos);
        pos += script_len as usize; // scriptPubKey
    }

    // Skip nLockTime (4 bytes) and nExpiryHeight (4 bytes).
    pos += 8;

    // Now `pos` points to valueBalanceSapling (8 bytes i64 LE). Set to 0.
    assert!(
        pos + 8 <= tx_bytes.len(),
        "transaction too short to contain valueBalanceSapling"
    );
    tx_bytes[pos..pos + 8].copy_from_slice(&0i64.to_le_bytes());

    let tx = Transaction::zcash_deserialize(tx_bytes.as_slice())
        .expect("patched V4 transaction should deserialize");

    // Remove transparent inputs/outputs that reference UTXOs not in the test state.
    // This test only cares about sapling anchors, not transparent validation.
    tx.with_transparent_inputs(vec![])
        .with_transparent_outputs(vec![])
}

/// Parse a CompactSize integer from `bytes` at the given `pos`, advancing `pos`.
fn parse_compact_size_bytes(bytes: &[u8], pos: &mut usize) -> u64 {
    let first = bytes[*pos];
    *pos += 1;
    match first {
        0xfd => {
            let val = u16::from_le_bytes([bytes[*pos], bytes[*pos + 1]]);
            *pos += 2;
            val as u64
        }
        0xfe => {
            let val = u32::from_le_bytes([
                bytes[*pos],
                bytes[*pos + 1],
                bytes[*pos + 2],
                bytes[*pos + 3],
            ]);
            *pos += 4;
            val as u64
        }
        0xff => {
            let val = u64::from_le_bytes([
                bytes[*pos],
                bytes[*pos + 1],
                bytes[*pos + 2],
                bytes[*pos + 3],
                bytes[*pos + 4],
                bytes[*pos + 5],
                bytes[*pos + 6],
                bytes[*pos + 7],
            ]);
            *pos += 8;
            val
        }
        n => n as u64,
    }
}

// Sapling

/// Check that, when primed with the first Sapling blocks, a Sapling Spend's referenced anchor is
/// validated.
#[test]
fn check_sapling_anchors() {
    let _init_guard = zebra_test::init();

    let (finalized_state, mut non_finalized_state, _genesis) = new_state_with_mainnet_genesis();

    // Delete the empty anchor from the database
    let mut batch = DiskWriteBatch::new();
    batch.delete_sapling_anchor(
        &finalized_state,
        &sapling::tree::NoteCommitmentTree::default().root(),
    );
    finalized_state
        .write_batch(batch)
        .expect("unexpected I/O error");

    // Create a block at height 1 that has the first Sapling note commitments
    let mut block1 = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into::<Block>()
        .expect("block should deserialize");

    // convert the coinbase transaction to a version that the non-finalized state will accept
    block1.transactions[0] = transaction_v4_from_coinbase(&block1.transactions[0]).into();

    // Prime finalized state with the Sapling start + 1, which has the first
    // Sapling note commitment
    let block_419201 = zebra_test::vectors::BLOCK_MAINNET_419201_BYTES
        .zcash_deserialize_into::<Block>()
        .expect("block should deserialize");

    block_419201
        .transactions
        .into_iter()
        .filter(|tx| tx.has_sapling_shielded_data())
        .for_each(|tx| {
            // Build a V4 transaction with zeroed value balance by serializing and patching bytes.
            // The transaction must have value_balance = 0 to pass chain value pool checks.
            let new_tx = build_v4_tx_with_sapling_data_zero_balance(tx.as_ref());
            block1.transactions.push(Arc::new(new_tx));
        });

    let block1 = Arc::new(block1).prepare();

    // Create a block at height == 2 that references the Sapling note commitment tree state
    // from earlier block
    let mut block2 = zebra_test::vectors::BLOCK_MAINNET_2_BYTES
        .zcash_deserialize_into::<Block>()
        .expect("block should deserialize");

    // convert the coinbase transaction to a version that the non-finalized state will accept
    block2.transactions[0] = transaction_v4_from_coinbase(&block2.transactions[0]).into();

    // Exercise Sapling anchor checking with Sapling start + 2, which refers to the note commitment
    // tree as of the last transaction of the previous block
    let block_419202 = zebra_test::vectors::BLOCK_MAINNET_419202_BYTES
        .zcash_deserialize_into::<Block>()
        .expect("block should deserialize");

    block_419202
        .transactions
        .into_iter()
        .filter(|tx| tx.has_sapling_shielded_data())
        .for_each(|tx| {
            // Build a V4 transaction with zeroed value balance by serializing and patching bytes.
            // The transaction must have value_balance = 0 to pass chain value pool checks.
            let new_tx = build_v4_tx_with_sapling_data_zero_balance(tx.as_ref());
            block2.transactions.push(Arc::new(new_tx));
        });

    let block2 = Arc::new(block2).prepare();

    let unmined_txs: Vec<_> = block2
        .block
        .transactions
        .iter()
        .map(UnminedTx::from)
        .collect();

    let check_unmined_tx_anchors_result = unmined_txs.iter().try_for_each(|unmined_tx| {
        tx_anchors_refer_to_final_treestates(
            &finalized_state.db,
            non_finalized_state.best_chain(),
            unmined_tx,
            None,
        )
    });

    assert!(matches!(
        check_unmined_tx_anchors_result,
        Err(ValidateContextError::UnknownSaplingAnchor { .. })
    ));

    assert!(validate_and_commit_non_finalized(
        &finalized_state.db,
        &mut non_finalized_state,
        block1
    )
    .is_ok());

    let check_unmined_tx_anchors_result = unmined_txs.iter().try_for_each(|unmined_tx| {
        tx_anchors_refer_to_final_treestates(
            &finalized_state.db,
            non_finalized_state.best_chain(),
            unmined_tx,
            None,
        )
    });

    assert!(check_unmined_tx_anchors_result.is_ok());

    assert_eq!(
        validate_and_commit_non_finalized(&finalized_state.db, &mut non_finalized_state, block2),
        Ok(())
    );
}

// Orchard

// TODO: create a test for orchard anchors without the note creation closure

/// From the note creation closure height of the Orchard pool, an Orchard anchor must be the final
/// treestate of a block below that height, in a block and in an unmined transaction, whether the
/// blocks from the closure height are non-finalized or finalized. The roots that those blocks
/// change the Orchard tree to are still valid anchors without the closure. The read state service
/// applies the rule of the non-finalized state that it reads.
///
/// The block at the closure height leaves the Orchard tree alone, or changes it.
#[tokio::test]
async fn check_orchard_anchors_after_note_creation_closure() {
    use zebra_chain::block::Height;

    for closure_height in [Height(2), Height(3)] {
        check_orchard_anchors_after_closure_height(closure_height).await;
    }
}

/// Checks the rule on Orchard anchors with the Orchard pool closed to note creation from
/// `closure_height`, which is 2 or 3. The block at height 2 leaves the Orchard tree alone, and
/// the block at height 3 changes it.
async fn check_orchard_anchors_after_closure_height(closure_height: zebra_chain::block::Height) {
    use zebra_chain::{
        block::Height,
        orchard,
        parameters::{Network, ShieldedPoolFreezes},
        shielded_pool::ShieldedPool,
        transaction::arbitrary::fake_v5_orchard_spend_transaction,
    };

    use tower::ServiceExt;

    use crate::{
        service::{
            check::anchors::OrchardAnchorClosure, non_finalized_state::NonFinalizedState,
            watch_receiver::WatchReceiver, ReadStateService,
        },
        ReadRequest, ReadResponse,
    };

    let _init_guard = zebra_test::init();

    let (mut finalized_state, mut non_finalized_state, _genesis) = new_state_with_mainnet_genesis();
    let db = finalized_state.db.clone();
    let closed = ShieldedPoolFreezes::default()
        .with_unchecked_note_creation_closure_height(ShieldedPool::Orchard, closure_height);
    non_finalized_state.orchard_anchor_closure = OrchardAnchorClosure::new(&closed);
    let closure = non_finalized_state
        .orchard_anchor_closure
        .clone()
        .expect("the Orchard pool has a closure height");

    // Returns the Mainnet block at `height`, with a transaction that has an Orchard action and
    // each of the `anchors`.
    let block = |height: u32, anchors: &[orchard::tree::Root]| {
        let mut block = Network::Mainnet
            .block_map()
            .get(&height)
            .expect("the Mainnet test vectors have the block")
            .zcash_deserialize_into::<Block>()
            .expect("block should deserialize");

        // convert the coinbase transaction to a version that the non-finalized state will accept
        block.transactions[0] = transaction_v4_from_coinbase(&block.transactions[0]).into();
        for (index, anchor) in (0u64..).zip(anchors) {
            let seed = u64::from(height) * 10 + index;
            block
                .transactions
                .push(Arc::new(fake_v5_orchard_spend_transaction(seed, *anchor)));
        }

        Arc::new(block).prepare()
    };
    let commit = |non_finalized_state: &mut NonFinalizedState, block| {
        validate_and_commit_non_finalized(&db, non_finalized_state, block)
    };
    let unmined_tx_anchor = |non_finalized_state: &NonFinalizedState, anchor| {
        tx_anchors_refer_to_final_treestates(
            &db,
            non_finalized_state.best_chain(),
            &UnminedTx::from(Arc::new(fake_v5_orchard_spend_transaction(1_000, anchor))),
            Some(&closure),
        )
    };
    let best_chain_root = |non_finalized_state: &NonFinalizedState, height| {
        *non_finalized_state
            .best_chain()
            .expect("the state has a best chain")
            .orchard_anchors_by_height
            .get(&Height(height))
            .expect("the best chain has the block")
    };
    let is_closed = |result: Result<(), ValidateContextError>, anchor| {
        matches!(
            result,
            Err(ValidateContextError::OrchardAnchorAfterNoteCreationClosure {
                anchor: rejected,
                closure_height: rejected_from,
                ..
            }) if rejected == anchor && rejected_from == closure_height
        )
    };

    let empty_root = orchard::tree::NoteCommitmentTree::default().root();

    // Block 1 changes the Orchard tree, and block 2 leaves it alone. So at closure height 2, the
    // root of the block at the closure height is still the root of the last block below it.
    commit(&mut non_finalized_state, block(1, &[empty_root])).expect("block 1 is valid");
    let root_1 = best_chain_root(&non_finalized_state, 1);
    assert_ne!(root_1, empty_root);

    commit(&mut non_finalized_state, block(2, &[])).expect("block 2 is valid");
    assert_eq!(best_chain_root(&non_finalized_state, 2), root_1);

    // From the closure height, the roots of the blocks below it are valid anchors: the root
    // of the finalized genesis block, and the root of a non-finalized block.
    for anchor in [empty_root, root_1] {
        assert_eq!(unmined_tx_anchor(&non_finalized_state, anchor), Ok(()));
    }
    commit(&mut non_finalized_state, block(3, &[empty_root, root_1])).expect("block 3 is valid");
    let root_3 = best_chain_root(&non_finalized_state, 3);
    assert_ne!(root_3, root_1);

    // Block 3 is at closure height 3, and above closure height 2. The root that it changed the
    // tree to isn't a valid anchor, in the next block or in an unmined transaction.
    assert!(is_closed(
        unmined_tx_anchor(&non_finalized_state, root_3),
        root_3
    ));
    assert!(is_closed(
        commit(&mut non_finalized_state, block(4, &[root_3])),
        root_3
    ));

    // Without the closure, it is a valid anchor.
    let mut open_state = non_finalized_state.clone();
    open_state.orchard_anchor_closure = None;
    assert_eq!(commit(&mut open_state, block(4, &[root_3])), Ok(()));

    // A block with a valid anchor changes the tree again, to a root that is also rejected.
    commit(&mut non_finalized_state, block(4, &[root_1])).expect("block 4 is valid");
    let root_4 = best_chain_root(&non_finalized_state, 4);
    assert_ne!(root_4, root_3);

    // The read state service answers the mempool's request with the rule of the non-finalized
    // state in its channel.
    let read_state_request = |non_finalized_state: &NonFinalizedState, anchor| {
        let (_sender, receiver) = tokio::sync::watch::channel(non_finalized_state.clone());
        let read_state =
            ReadStateService::new(&finalized_state, None, WatchReceiver::new(receiver));
        let transaction = Arc::new(fake_v5_orchard_spend_transaction(1_000, anchor));

        read_state.oneshot(ReadRequest::CheckBestChainTipNullifiersAndAnchors(
            UnminedTx::from(transaction),
        ))
    };
    for (state, anchor) in [
        (&non_finalized_state, root_1),
        (&open_state, root_1),
        (&open_state, root_3),
    ] {
        assert!(matches!(
            read_state_request(state, anchor).await,
            Ok(ReadResponse::ValidBestChainTipNullifiersAndAnchors)
        ));
    }
    let error = read_state_request(&non_finalized_state, root_3)
        .await
        .expect_err("the anchor is the root that a block from the closure height changed to");
    assert!(
        matches!(
            error.downcast_ref(),
            Some(ValidateContextError::OrchardAnchorAfterNoteCreationClosure { anchor, .. })
                if *anchor == root_3
        ),
        "unexpected error: {error:?}"
    );

    // The roots are rejected while their blocks are non-finalized, and as each block from the
    // closure height is finalized.
    for finalized_tip in [0, 2, 3, 4] {
        while db.finalized_tip_height() < Some(Height(finalized_tip)) {
            let block = non_finalized_state.finalize();
            finalized_state
                .commit_finalized_direct(block, None, "test")
                .expect("the block is valid");
        }

        for anchor in [root_3, root_4] {
            assert!(
                is_closed(unmined_tx_anchor(&non_finalized_state, anchor), anchor),
                "closure height: {closure_height:?}, finalized tip: {finalized_tip}, \
                 anchor: {anchor:?}"
            );
        }
        for anchor in [empty_root, root_1] {
            assert_eq!(
                unmined_tx_anchor(&non_finalized_state, anchor),
                Ok(()),
                "closure height: {closure_height:?}, finalized tip: {finalized_tip}, \
                 anchor: {anchor:?}"
            );
        }
    }

    // A node that starts with these finalized blocks reads their roots before its first lookup.
    let restarted = OrchardAnchorClosure::new(&closed).expect("the pool has a closure height");
    assert_eq!(restarted.finalized_roots_read_up_to(), None);
    restarted.load_finalized_roots(&db);
    assert_eq!(restarted.finalized_roots_read_up_to(), Some(Height(4)));
    let below_closure = closure_height
        .previous()
        .expect("the closure height is above the genesis block");
    for anchor in [root_3, root_4] {
        assert!(restarted.rejects(&db, None, Height(5), &anchor));
        // The rule doesn't apply to a transaction in a block below the closure height.
        assert!(!restarted.rejects(&db, None, below_closure, &anchor));
    }
    for anchor in [empty_root, root_1] {
        assert!(!restarted.rejects(&db, None, Height(5), &anchor));
    }
}

/// The rule on Orchard anchors reads the roots of the chain that a block extends. Two chains
/// that fork below the closure height each accept their own last root below it, reject the root
/// that their own block at the closure height created, and reject a root that only the other
/// chain has as an unknown anchor. The best chain keeps doing so while its blocks are finalized.
#[test]
fn check_orchard_anchors_after_note_creation_closure_on_competing_chains() {
    use zebra_chain::{
        block::Height,
        orchard,
        parameters::{Network, ShieldedPoolFreezes},
        shielded_pool::ShieldedPool,
        transaction::arbitrary::fake_v5_orchard_spend_transaction,
    };

    use crate::{
        service::{
            check::anchors::OrchardAnchorClosure,
            non_finalized_state::{Chain, NonFinalizedState},
        },
        tests::FakeChainHelper,
    };

    let _init_guard = zebra_test::init();

    const CLOSURE_HEIGHT: Height = Height(3);

    let (mut finalized_state, mut non_finalized_state, _genesis) = new_state_with_mainnet_genesis();
    let db = finalized_state.db.clone();
    let closed = ShieldedPoolFreezes::default()
        .with_unchecked_note_creation_closure_height(ShieldedPool::Orchard, CLOSURE_HEIGHT);
    non_finalized_state.orchard_anchor_closure = OrchardAnchorClosure::new(&closed);
    let closure = non_finalized_state
        .orchard_anchor_closure
        .clone()
        .expect("the Orchard pool has a closure height");

    // Returns `block` with a transaction that has an Orchard action and each of the `anchors`,
    // in place of its transactions after the coinbase transaction. Each block has its own `id`.
    let with_anchors = |block: Arc<Block>, id: u64, anchors: &[orchard::tree::Root]| {
        let mut block = Block::clone(&block);
        block.transactions.truncate(1);
        for (index, anchor) in (0u64..).zip(anchors) {
            block
                .transactions
                .push(Arc::new(fake_v5_orchard_spend_transaction(
                    id * 10 + index,
                    *anchor,
                )));
        }
        Arc::new(block)
    };
    let commit = |non_finalized_state: &mut NonFinalizedState, block: &Arc<Block>| {
        validate_and_commit_non_finalized(&db, non_finalized_state, block.clone().prepare())
    };
    let chain_with_tip = |non_finalized_state: &NonFinalizedState, tip: &Arc<Block>| {
        non_finalized_state
            .find_chain(|chain| chain.non_finalized_tip_hash() == tip.hash())
            .expect("the state has a chain with the tip")
    };
    let root = |chain: &Arc<Chain>, height| {
        *chain
            .orchard_anchors_by_height
            .get(&Height(height))
            .expect("the chain has the block")
    };
    let unmined_tx_anchor = |chain: Option<&Arc<Chain>>, anchor| {
        tx_anchors_refer_to_final_treestates(
            &db,
            chain,
            &UnminedTx::from(Arc::new(fake_v5_orchard_spend_transaction(1_000, anchor))),
            Some(&closure),
        )
    };
    let is_closed = |result: Result<(), ValidateContextError>, anchor| {
        matches!(
            result,
            Err(ValidateContextError::OrchardAnchorAfterNoteCreationClosure {
                anchor: rejected,
                closure_height: CLOSURE_HEIGHT,
                ..
            }) if rejected == anchor
        )
    };
    let is_unknown = |result: Result<(), ValidateContextError>, anchor| {
        matches!(
            result,
            Err(ValidateContextError::UnknownOrchardAnchor { anchor: unknown, .. })
                if unknown == anchor
        )
    };

    let empty_root = orchard::tree::NoteCommitmentTree::default().root();

    // Both chains have block 1.
    let mut block_1 = Network::Mainnet
        .block_map()
        .get(&1)
        .expect("the Mainnet test vectors have the block")
        .zcash_deserialize_into::<Block>()
        .expect("block should deserialize");
    // convert the coinbase transaction to a version that the non-finalized state will accept
    block_1.transactions[0] = transaction_v4_from_coinbase(&block_1.transactions[0]).into();
    let block_1 = with_anchors(Arc::new(block_1), 1, &[empty_root]);
    commit(&mut non_finalized_state, &block_1).expect("block 1 is valid");

    // The chains fork at height 2, below the closure height, where each changes the Orchard
    // tree to its own root. The best chain has more work.
    let best_2 = with_anchors(block_1.make_fake_child().set_work(100), 2, &[empty_root]);
    let side_2 = with_anchors(block_1.make_fake_child().set_work(50), 3, &[empty_root]);
    for block in [&best_2, &side_2] {
        commit(&mut non_finalized_state, block).expect("block 2 is valid");
    }
    let best_root_2 = root(&chain_with_tip(&non_finalized_state, &best_2), 2);
    let side_root_2 = root(&chain_with_tip(&non_finalized_state, &side_2), 2);
    assert_ne!(best_root_2, side_root_2);

    // At the closure height, each chain accepts its own last root below that height, and
    // doesn't know the other chain's.
    let best_3 = with_anchors(best_2.make_fake_child(), 4, &[best_root_2]);
    let side_3 = with_anchors(side_2.make_fake_child(), 5, &[side_root_2]);
    for (block, parent, other_root) in [
        (&best_3, &best_2, side_root_2),
        (&side_3, &side_2, best_root_2),
    ] {
        let chain = chain_with_tip(&non_finalized_state, parent);
        assert!(is_unknown(
            unmined_tx_anchor(Some(&chain), other_root),
            other_root
        ));
        let unknown = with_anchors(parent.make_fake_child(), 6, &[other_root]);
        assert!(is_unknown(
            commit(&mut non_finalized_state, &unknown),
            other_root
        ));

        commit(&mut non_finalized_state, block).expect("block 3 is valid");
    }
    let best_root_3 = root(&chain_with_tip(&non_finalized_state, &best_3), 3);
    let side_root_3 = root(&chain_with_tip(&non_finalized_state, &side_3), 3);
    assert_ne!(best_root_3, side_root_3);

    // Above the closure height, each chain rejects the root that its own block at the closure
    // height created, still accepts its own last root below that height, and doesn't know the
    // other chain's roots.
    for (tip, own_root_2, own_root_3, other_root_3) in [
        (&best_3, best_root_2, best_root_3, side_root_3),
        (&side_3, side_root_2, side_root_3, best_root_3),
    ] {
        let chain = chain_with_tip(&non_finalized_state, tip);
        assert_eq!(unmined_tx_anchor(Some(&chain), own_root_2), Ok(()));
        assert!(is_closed(
            unmined_tx_anchor(Some(&chain), own_root_3),
            own_root_3
        ));
        assert!(is_unknown(
            unmined_tx_anchor(Some(&chain), other_root_3),
            other_root_3
        ));

        let closed = with_anchors(tip.make_fake_child(), 7, &[own_root_3]);
        assert!(is_closed(
            commit(&mut non_finalized_state, &closed),
            own_root_3
        ));
    }
    let best_4 = with_anchors(best_3.make_fake_child().set_work(100), 8, &[best_root_2]);
    commit(&mut non_finalized_state, &best_4).expect("block 4 is valid");
    let best_root_4 = root(&chain_with_tip(&non_finalized_state, &best_4), 4);

    // The best chain gives the same answers while its blocks are finalized, which drops the
    // side chain.
    for finalized_tip in [1, 2, 3, 4] {
        while db.finalized_tip_height() < Some(Height(finalized_tip)) {
            let block = non_finalized_state.finalize();
            finalized_state
                .commit_finalized_direct(block, None, "test")
                .expect("the block is valid");
        }
        let best_chain = non_finalized_state.best_chain();

        for anchor in [empty_root, best_root_2] {
            assert_eq!(
                unmined_tx_anchor(best_chain, anchor),
                Ok(()),
                "finalized tip: {finalized_tip}, anchor: {anchor:?}"
            );
        }
        for anchor in [best_root_3, best_root_4] {
            assert!(
                is_closed(unmined_tx_anchor(best_chain, anchor), anchor),
                "finalized tip: {finalized_tip}, anchor: {anchor:?}"
            );
        }
        if finalized_tip >= 2 {
            assert_eq!(non_finalized_state.chain_count(), best_chain.iter().count());
            for anchor in [side_root_2, side_root_3] {
                assert!(
                    is_unknown(unmined_tx_anchor(best_chain, anchor), anchor),
                    "finalized tip: {finalized_tip}, anchor: {anchor:?}"
                );
            }
        }
    }
}

/// A closure doesn't apply to the blocks that a node already stores. A node that restarts with a
/// closure height at or below its non-finalized blocks restores them from its backup, even if one
/// of them has an Orchard anchor that the closure rejects. It applies the closure to the blocks
/// that it validates after that.
#[tokio::test]
async fn note_creation_closure_keeps_blocks_restored_from_backup() {
    use zebra_chain::{
        block::Height,
        orchard,
        parameters::{Network, ShieldedPoolFreezes},
        shielded_pool::ShieldedPool,
        transaction::arbitrary::fake_v5_orchard_spend_transaction,
    };

    use crate::service::non_finalized_state::NonFinalizedState;

    let _init_guard = zebra_test::init();

    const CLOSURE_HEIGHT: Height = Height(2);

    let (finalized_state, mut non_finalized_state, _genesis) = new_state_with_mainnet_genesis();
    let db = finalized_state.db.clone();

    // Returns the Mainnet block at `height`, with a transaction that has an Orchard action and
    // `anchor`.
    let block = |height: u32, anchor: orchard::tree::Root| {
        let mut block = Network::Mainnet
            .block_map()
            .get(&height)
            .expect("the Mainnet test vectors have the block")
            .zcash_deserialize_into::<Block>()
            .expect("block should deserialize");

        // convert the coinbase transaction to a version that the non-finalized state will accept
        block.transactions[0] = transaction_v4_from_coinbase(&block.transactions[0]).into();
        block
            .transactions
            .push(Arc::new(fake_v5_orchard_spend_transaction(
                height.into(),
                anchor,
            )));

        Arc::new(block).prepare()
    };
    let commit = |non_finalized_state: &mut NonFinalizedState, block| {
        validate_and_commit_non_finalized(&db, non_finalized_state, block)
    };
    let best_chain_root = |non_finalized_state: &NonFinalizedState, height| {
        *non_finalized_state
            .best_chain()
            .expect("the state has a best chain")
            .orchard_anchors_by_height
            .get(&Height(height))
            .expect("the best chain has the block")
    };

    // Without a closure, block 3 is valid with the root that block 2 changed the Orchard tree to.
    let empty_root = orchard::tree::NoteCommitmentTree::default().root();
    commit(&mut non_finalized_state, block(1, empty_root)).expect("block 1 is valid");
    let root_1 = best_chain_root(&non_finalized_state, 1);
    commit(&mut non_finalized_state, block(2, root_1)).expect("block 2 is valid");
    let root_2 = best_chain_root(&non_finalized_state, 2);
    assert_ne!(root_2, root_1);
    commit(&mut non_finalized_state, block(3, root_2)).expect("block 3 is valid");

    let backup_dir = tempfile::tempdir().expect("a temporary directory can be created");
    non_finalized_state.write_to_backup(backup_dir.path());

    // The node restarts with the Orchard pool closed from the height of block 2. The closure
    // rejects the anchor of block 3 in a new block, but block 3 is restored.
    let closed = ShieldedPoolFreezes::default()
        .with_unchecked_note_creation_closure_height(ShieldedPool::Orchard, CLOSURE_HEIGHT);
    let (mut restored, _sender, _receiver) = NonFinalizedState::new(&Network::Mainnet)
        .with_backup_and_shielded_pool_freezes(
            Some(backup_dir.path().to_path_buf()),
            &db,
            true,
            true,
            closed,
        )
        .await;
    assert_eq!(restored.best_tip(), non_finalized_state.best_tip());
    assert_eq!(
        restored.best_tip().map(|(height, _)| height),
        Some(Height(3))
    );

    // The restored state applies the closure to the next block.
    assert!(matches!(
        commit(&mut restored, block(4, root_2)),
        Err(ValidateContextError::OrchardAnchorAfterNoteCreationClosure {
            anchor,
            closure_height: CLOSURE_HEIGHT,
            ..
        }) if anchor == root_2
    ));
    commit(&mut restored, block(4, root_1)).expect("block 4 is valid");
}
