//! The note creation closure of the Sapling and Orchard pools, with the real state and both
//! transaction verifiers.
//!
//! Every note, anchor, proof and signature is real. The transaction builder of
//! `zcash_primitives` always enables the outputs of an Orchard bundle, and pads a Sapling bundle
//! with outputs, so its transactions break a closure. The Orchard builder makes the Orchard
//! withdrawals that have outputs disabled.

use std::convert::Infallible;

use chrono::{DateTime, Utc};
use orchard::{
    builder::BundleType,
    bundle::{BundleVersion, Flags},
    circuit::OrchardCircuitVersion,
    keys::{FullViewingKey, Scope, SpendAuthorizingKey},
    tree::MerklePath,
};
use rand::{rngs::StdRng, SeedableRng};
use zcash_primitives::transaction::builder::{cached_orchard_proving_key, BuildConfig, Builder};
use zcash_protocol::{memo::MemoBytes, value::ZatBalance};

use zebra_chain::{
    block::ChainHistoryBlockTxAuthCommitmentHash,
    parameters::{NoteCreationClosureHeights, ShieldedPoolFreezes},
    shielded_pool::ShieldedPool,
    transaction::HashType,
};
use zebra_state as zs;

use crate::transaction::{BlockRequest, MempoolRequest, MempoolTxVerifier};

use super::{
    value_pools::{build, path, zatoshis, Values, Wallet, SUBSIDY},
    *,
};

/// The height from which the Sapling and Orchard pools are closed to note creation. NU8
/// activates two blocks below it.
const CLOSURE_HEIGHT: Height = Height(6);

/// The fee of an Orchard withdrawal that has outputs disabled, in zatoshis.
const WITHDRAWAL_FEE: u64 = 10_000;

/// The fee of a transaction with three logical actions that the builder of `zcash_primitives`
/// makes, in zatoshis.
const BUILDER_FEE: u64 = 3_000;

/// The values of the Orchard notes that the coinbase transaction of block 1 creates.
const NOTES: [i64; 4] = [100_000_000, 150_000_000, 175_000_000, 200_000_000];

type State = tower::buffer::Buffer<
    tower::util::BoxService<zs::Request, zs::Response, BoxError>,
    zs::Request,
>;

/// A node that closes the Sapling and Orchard pools to note creation from [`CLOSURE_HEIGHT`],
/// and the notes of the test's keys in its chain.
struct Node {
    network: Network,
    freezes: ShieldedPoolFreezes,
    state: State,
    read: zs::ReadStateService,
    wallet: Wallet,
}

impl Node {
    /// Returns the block verifier's verdict on `block` as the next block of the chain. It
    /// commits a valid block to the state.
    async fn commit(&mut self, mut block: Arc<Block>) -> Result<(), VerifyBlockError> {
        let zs::ReadResponse::ChainInfo(info) = self
            .read
            .clone()
            .oneshot(zs::ReadRequest::ChainInfo)
            .await
            .unwrap()
        else {
            panic!("expected chain info")
        };
        let auth_root = block.auth_data_root();
        let header = Arc::make_mut(&mut Arc::make_mut(&mut block).header);
        header.previous_block_hash = info.tip_hash;
        header.time = info.cur_time.into();
        header.difficulty_threshold = info.expected_difficulty;
        header.commitment_bytes =
            <[u8; 32]>::from(ChainHistoryBlockTxAuthCommitmentHash::from_commitments(
                &info
                    .chain_history_root
                    .unwrap_or(block::CHAIN_HISTORY_ACTIVATION_RESERVED.into()),
                &auth_root,
            ))
            .into();

        let transactions = BlockTxVerifier::new(&self.network, self.state.clone())
            .with_shielded_pool_freezes(self.freezes);
        let transactions = tower::buffer::Buffer::new(transactions, 1);
        SemanticBlockVerifier::new(&self.network, self.state.clone(), transactions)
            .with_shielded_pool_freezes(self.freezes)
            .oneshot(Request::Commit(block.clone()))
            .await?;
        for transaction in &block.transactions {
            self.wallet.scan(transaction);
        }

        Ok(())
    }

    /// Returns the verdicts of the block and the mempool transaction verifier on `transaction`
    /// at `height`, in that order. The mempool verifier asks the state for the anchors and
    /// nullifiers, and the block verifier leaves them to the commit of the block.
    async fn verdicts(
        &self,
        transaction: &Arc<Transaction>,
        height: Height,
    ) -> [Result<(), TransactionError>; 2] {
        let block = BlockTxVerifier::new(&self.network, self.state.clone())
            .with_shielded_pool_freezes(self.freezes)
            .oneshot(BlockRequest {
                transaction_hash: transaction.hash(),
                transaction: transaction.clone(),
                known_utxos: Arc::new(HashMap::new()),
                height,
                time: DateTime::<Utc>::MAX_UTC,
            })
            .await
            .map(|_response| ());
        let mempool = MempoolTxVerifier::new_for_tests(&self.network, self.state.clone())
            .with_shielded_pool_freezes(self.freezes)
            .oneshot(MempoolRequest {
                transaction: transaction.clone().into(),
                height,
            })
            .await
            .map(|_response| ());

        [block, mempool]
    }

    /// Returns a signed and proven V6 transaction that withdraws the Orchard `note` at
    /// `position` to a transparent output, with outputs disabled, and pays [`WITHDRAWAL_FEE`].
    /// Its anchor is the root of the Orchard tree with its first `tree_size` note commitments.
    /// Each transaction has its own `seed`.
    fn withdrawal(
        &self,
        (position, note): (usize, orchard::Note),
        tree_size: usize,
        seed: u64,
    ) -> Arc<Transaction> {
        let key = Wallet::orchard_key();
        let siblings = path(&self.wallet.orchard_leaves[0][..tree_size], position)
            .try_into()
            .unwrap();
        let merkle_path = MerklePath::from_parts(position.try_into().unwrap(), siblings);
        let anchor = merkle_path.root(note.commitment().into());

        let version = BundleVersion::orchard_v3();
        // Spends enabled, outputs disabled, and no cross-address transfers, as the Orchard pool
        // requires from NU6.3.
        let flags =
            Flags::from_byte(0b01, version).expect("the flags are valid for the Orchard pool");
        let mut rng = StdRng::seed_from_u64(seed);
        let mut builder =
            orchard::builder::Builder::new(BundleType::UNPADDED, version, flags, anchor).unwrap();
        builder
            .add_spend(FullViewingKey::from(&key), note, merkle_path)
            .unwrap();
        let proved = builder
            .build::<ZatBalance>(&mut rng)
            .unwrap()
            .unwrap()
            .0
            .create_proof(
                cached_orchard_proving_key(OrchardCircuitVersion::PostNu6_3),
                &mut rng,
            )
            .unwrap();

        let output = transparent::Output {
            value: (note.value().inner() - WITHDRAWAL_FEE).try_into().unwrap(),
            lock_script: transparent::Script::new(&lock_script().0 .0),
        };
        let keys = [SpendAuthorizingKey::from(&key)];
        let mut signed = |sighash| {
            Transaction::test_v6_with_bundles(
                NetworkUpgrade::Nu8,
                Vec::new(),
                vec![output.clone()],
                LockTime::unlocked(),
                Height(0),
                Some(
                    proved
                        .clone()
                        .apply_signatures(&mut rng, sighash, &keys)
                        .unwrap(),
                ),
                None,
            )
        };
        // The sighash leaves out the signatures, so a transaction with provisional signatures
        // has the sighash that the real signatures sign.
        let sighash = signed([0; 32])
            .sighasher(
                NetworkUpgrade::Nu8,
                Arc::new(Vec::new()),
                Arc::new(Vec::new()),
            )
            .unwrap()
            .sighash(HashType::ALL, None);
        let transaction = signed(sighash.0);
        assert_eq!(
            transaction
                .orchard_flags()
                .map(|flags| flags.outputs_enabled()),
            Some(false)
        );

        Arc::new(transaction)
    }
}

/// Returns `true` if `error` is the state's rejection of an Orchard anchor from
/// [`CLOSURE_HEIGHT`].
fn is_late_anchor(error: &zs::ValidateContextError) -> bool {
    matches!(
        error,
        zs::ValidateContextError::OrchardAnchorAfterNoteCreationClosure {
            closure_height: CLOSURE_HEIGHT,
            ..
        }
    )
}

/// With the Sapling and Orchard pools closed to note creation from a height after NU8, the real
/// state and both transaction verifiers accept transactions that create notes in those pools
/// below that height, and reject them from it. They accept an Orchard withdrawal that has
/// outputs disabled on both sides of that height, with the root of a block below it as its
/// anchor. They reject one whose anchor is the root that a block from that height changed the
/// Orchard tree to, while that block is non-finalized and after it is finalized. A transaction
/// that creates an Ironwood note stays valid.
#[test]
fn nu8_note_creation_closure_accepts_withdrawals_and_rejects_note_creation() {
    let _init_guard = zebra_test::init();
    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            canopy: Some(1),
            nu5: Some(1),
            nu6: Some(1),
            nu6_1: Some(1),
            nu6_2: Some(1),
            nu6_3: Some(2),
            nu7: Some(3),
            nu8: Some(4),
            ..Default::default()
        }
        .into(),
    );
    let freezes = ShieldedPoolFreezes::builtin(&network)
        .with_note_creation_closure_heights(
            &network,
            &NoteCreationClosureHeights {
                sapling: Some(CLOSURE_HEIGHT),
                orchard: Some(CLOSURE_HEIGHT),
            },
        )
        .expect("the closure height is above the NU8 activation height");
    let closed = |pool| TransactionError::NoteCreationClosed {
        pool,
        closure_height: CLOSURE_HEIGHT,
    };
    let below = CLOSURE_HEIGHT.previous().unwrap();

    // The state's tasks belong to this runtime, which shuts down before the test returns. Only
    // the proof and signature verifiers' workers use the shared runtime.
    let state_runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let (state, read) = state_runtime.block_on(async {
        let (state, read, _, _) =
            zs::init(zs::Config::ephemeral(), &network, Height(0), freezes, 0).await;
        (tower::buffer::Buffer::new(state, 10), read)
    });
    let mut node = Node {
        network: network.clone(),
        freezes,
        state,
        read,
        wallet: Wallet {
            network: network.clone(),
            sapling_leaves: Vec::new(),
            orchard_leaves: Default::default(),
            sapling_notes: Vec::new(),
            orchard_notes: Default::default(),
            outputs: Vec::new(),
        },
    };

    zebra_test::MULTI_THREADED_RUNTIME.block_on(async move {
        node.state
            .clone()
            .oneshot(zs::Request::CommitCheckpointVerifiedBlock(
                block::genesis::regtest_genesis_block().into(),
            ))
            .await
            .unwrap();

        // A coinbase transaction can pay to the Orchard pool until NU6.3, and to the Sapling
        // pool until NU8. Block 1 creates the Orchard notes, and block 2 a Sapling note.
        for height in [Height(1), Height(2)] {
            let mut builder = Builder::new(
                network.clone(),
                height.0.into(),
                BuildConfig::Coinbase { miner_data: None },
            );
            if height == Height(1) {
                let address =
                    FullViewingKey::from(&Wallet::orchard_key()).address_at(0u32, Scope::External);
                for value in NOTES {
                    builder
                        .add_orchard_output::<Infallible>(
                            Some([0; 32].into()),
                            address,
                            zatoshis(value),
                            MemoBytes::empty(),
                        )
                        .unwrap();
                }
            } else {
                let viewing_key = Wallet::sapling_key().to_diversifiable_full_viewing_key();
                builder
                    .add_sapling_output::<Infallible>(
                        Some(sapling_crypto::keys::OutgoingViewingKey([0; 32])),
                        viewing_key.default_address().1,
                        zatoshis(SUBSIDY),
                        MemoBytes::empty(),
                    )
                    .unwrap();
            }
            let coinbase = build(builder, height, &Default::default(), &[], &[]);
            node.commit(block_with(&network, vec![coinbase]))
                .await
                .unwrap_or_else(|error| panic!("block {height:?} is valid: {error:?}"));
        }
        for height in [Height(3), Height(4)] {
            node.commit(block_at(&network, height, 0, Vec::new()))
                .await
                .unwrap_or_else(|error| panic!("block {height:?} is valid: {error:?}"));
        }
        assert_eq!(NOTES.iter().sum::<i64>(), SUBSIDY);
        let notes = node.wallet.orchard_notes[0].clone();
        let note = |value: i64| {
            *notes
                .iter()
                .find(|(_, note)| note.value().inner() == value as u64)
                .expect("block 1 created the note")
        };
        let miner_fees = |fees: u64| fees * 4 / 10;

        // Below the closure height, a transaction can create an Orchard note, and an Orchard
        // withdrawal can have outputs disabled.
        let tree_size = node.wallet.orchard_leaves[0].len();
        let with_change = node.wallet.v7(
            below,
            Values {
                orchard: NOTES[0],
                ..Default::default()
            },
            Values {
                orchard: 50_000_000,
                transparent: 50_000_000 - BUILDER_FEE as i64,
                ..Default::default()
            },
        );
        assert_eq!(stated_fee(&with_change), Some(BUILDER_FEE));
        let withdrawal = node.withdrawal(note(NOTES[1]), tree_size, 1);
        for transaction in [&with_change, &withdrawal] {
            assert_eq!(node.verdicts(transaction, below).await, [Ok(()), Ok(())]);
        }
        node.commit(block_at(
            &network,
            below,
            miner_fees(BUILDER_FEE + WITHDRAWAL_FEE),
            vec![with_change, withdrawal],
        ))
        .await
        .expect("the block below the closure height is valid");
        // The Orchard tree of the last block below the closure height.
        let open_tree_size = node.wallet.orchard_leaves[0].len();
        assert!(open_tree_size > tree_size);

        // From the closure height, both verifiers reject a transaction that creates an Orchard
        // note, and one that has Sapling outputs, which they accept below that height.
        let with_change = node.wallet.v7(
            CLOSURE_HEIGHT,
            Values {
                orchard: NOTES[3],
                ..Default::default()
            },
            Values {
                orchard: 100_000_000,
                transparent: 100_000_000 - BUILDER_FEE as i64,
                ..Default::default()
            },
        );
        let sapling = node.wallet.v7(
            Height(CLOSURE_HEIGHT.0 + 1),
            Values {
                sapling: SUBSIDY,
                ..Default::default()
            },
            Values {
                transparent: SUBSIDY - BUILDER_FEE as i64,
                ..Default::default()
            },
        );
        assert!(sapling.sapling_outputs().next().is_some());
        for (transaction, pool) in [
            (&with_change, ShieldedPool::Orchard),
            (&sapling, ShieldedPool::Sapling),
        ] {
            assert_eq!(node.verdicts(transaction, below).await, [Ok(()), Ok(())]);
            assert_eq!(
                node.verdicts(transaction, CLOSURE_HEIGHT).await,
                [Err(closed(pool)), Err(closed(pool))]
            );
            let result = node
                .commit(block_at(
                    &network,
                    CLOSURE_HEIGHT,
                    miner_fees(BUILDER_FEE),
                    vec![transaction.clone()],
                ))
                .await;
            assert!(
                matches!(&result, Err(VerifyBlockError::Transaction(error)) if *error == closed(pool)),
                "unexpected result: {result:?}"
            );
        }

        // At the closure height, they accept an Orchard withdrawal that has outputs disabled,
        // and a transaction that creates an Ironwood note.
        let withdrawal = node.withdrawal(note(NOTES[2]), open_tree_size, 2);
        let ironwood = node.wallet.v7(
            CLOSURE_HEIGHT,
            Values {
                transparent: 50_000_000 - BUILDER_FEE as i64,
                ..Default::default()
            },
            Values {
                ironwood: 50_000_000 - 2 * BUILDER_FEE as i64,
                ..Default::default()
            },
        );
        assert!(ironwood
            .ironwood_flags()
            .is_some_and(|flags| flags.outputs_enabled()));
        for transaction in [&withdrawal, &ironwood] {
            assert_eq!(
                node.verdicts(transaction, CLOSURE_HEIGHT).await,
                [Ok(()), Ok(())]
            );
        }
        node.commit(block_at(
            &network,
            CLOSURE_HEIGHT,
            miner_fees(WITHDRAWAL_FEE + BUILDER_FEE),
            vec![withdrawal, ironwood],
        ))
        .await
        .expect("the block at the closure height is valid");
        // The withdrawal's action changed the Orchard tree at the closure height.
        let closed_tree_size = node.wallet.orchard_leaves[0].len();
        assert!(closed_tree_size > open_tree_size);

        // Above the closure height, the state rejects a withdrawal whose anchor is the root
        // that the block at the closure height created, in a mempool transaction and in a
        // block, and accepts one whose anchor is the root of the last block below that height.
        let above = CLOSURE_HEIGHT.next().unwrap();
        let late = node.withdrawal(note(NOTES[3]), closed_tree_size, 3);
        let [block_verdict, mempool_verdict] = node.verdicts(&late, above).await;
        assert_eq!(block_verdict, Ok(()));
        assert!(
            matches!(
                &mempool_verdict,
                Err(TransactionError::ValidateContextError(error)) if is_late_anchor(error)
            ),
            "unexpected verdict: {mempool_verdict:?}"
        );
        let result = node
            .commit(block_at(
                &network,
                above,
                miner_fees(WITHDRAWAL_FEE),
                vec![late],
            ))
            .await;
        assert!(
            matches!(
                &result,
                Err(VerifyBlockError::Commit(zs::CommitBlockError::ValidateContextError(error)))
                    if is_late_anchor(error)
            ),
            "unexpected result: {result:?}"
        );

        let withdrawal = node.withdrawal(note(NOTES[3]), open_tree_size, 4);
        assert_eq!(node.verdicts(&withdrawal, above).await, [Ok(()), Ok(())]);
        node.commit(block_at(
            &network,
            above,
            miner_fees(WITHDRAWAL_FEE),
            vec![withdrawal],
        ))
        .await
        .expect("the block above the closure height is valid");

        // The state gives the same answers after it finalizes the block at the closure height,
        // which was non-finalized until now.
        assert!(node.read.db().finalized_tip_height() < Some(below));
        let mut height = above;
        while node.read.db().finalized_tip_height() < Some(CLOSURE_HEIGHT) {
            height = height.next().unwrap();
            node.commit(block_at(&network, height, 0, Vec::new()))
                .await
                .unwrap_or_else(|error| panic!("block {height:?} is valid: {error:?}"));
        }
        let height = height.next().unwrap();
        // The note that the transaction with change created below the closure height.
        let change = *node.wallet.orchard_notes[0]
            .iter()
            .find(|(_, note)| note.value().inner() == 50_000_000)
            .expect("the wallet has the change note");
        let late = node.withdrawal(change, closed_tree_size, 5);
        let [_, mempool_verdict] = node.verdicts(&late, height).await;
        assert!(
            matches!(
                &mempool_verdict,
                Err(TransactionError::ValidateContextError(error)) if is_late_anchor(error)
            ),
            "unexpected verdict: {mempool_verdict:?}"
        );
        let result = node
            .commit(block_at(
                &network,
                height,
                miner_fees(WITHDRAWAL_FEE),
                vec![late],
            ))
            .await;
        assert!(
            matches!(
                &result,
                Err(VerifyBlockError::Commit(zs::CommitBlockError::ValidateContextError(error)))
                    if is_late_anchor(error)
            ),
            "unexpected result: {result:?}"
        );

        let withdrawal = node.withdrawal(change, open_tree_size, 6);
        assert_eq!(node.verdicts(&withdrawal, height).await, [Ok(()), Ok(())]);
        node.commit(block_at(
            &network,
            height,
            miner_fees(WITHDRAWAL_FEE),
            vec![withdrawal],
        ))
        .await
        .expect("the block is valid after the closure height is finalized");
    });
}
