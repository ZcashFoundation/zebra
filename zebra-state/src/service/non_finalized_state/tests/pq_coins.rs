//! Post-quantum (PQ) coins in the non-finalized state: creating, spending and reorging them, and
//! the rule that each input kind spends only its own coin kind.
//!
//! The verifiers still refuse V7 transactions with PQ entries, so these tests run the state's
//! spend checks on the blocks directly, then push the blocks onto a [`Chain`].

use std::{collections::HashMap, sync::Arc};

use zebra_chain::{
    amount::{Amount, DeferredPoolBalanceChange},
    block::{Block, Height},
    parallel::tree::NoteCommitmentTrees,
    parameters::{Network, NetworkKind},
    transaction::{self, Transaction},
    transparent,
    value_balance::ValueBalance,
};

use crate::{
    arbitrary::Prepare,
    service::{check, finalized_state::FinalizedState, non_finalized_state::Chain},
    tests::{
        setup::{legacy_input, pq_input, pq_output, v7_transaction},
        FakeChainHelper,
    },
    Config, ContextuallyVerifiedBlock, ValidateContextError,
};

/// The value of each coin the tests move.
pub(super) const TRANSFER_VALUE: i64 = 1_000;

/// Returns a legacy output of [`TRANSFER_VALUE`] that pays a P2PKH address made from `seed`.
pub(super) fn legacy_output(seed: u8) -> transparent::Output {
    transparent::Output::new(
        Amount::try_from(TRANSFER_VALUE).expect("valid amount"),
        transparent::Address::from_pub_key_hash(NetworkKind::Mainnet, [seed; 20]).script(),
    )
}

/// Returns a PQ output of [`TRANSFER_VALUE`].
pub(super) fn transfer_pq_output() -> transparent::PqOutput {
    pq_output(TRANSFER_VALUE, 3)
}

/// Returns a child of `parent` that holds `parent`'s coinbase, with its height incremented, and
/// `transactions`.
pub(super) fn child_with(parent: &Arc<Block>, transactions: Vec<Transaction>) -> Arc<Block> {
    let mut block = Block::clone(&parent.make_fake_child());
    block.transactions.truncate(1);
    block
        .transactions
        .extend(transactions.into_iter().map(Arc::new));

    // Blocks with different transactions need different hashes.
    Arc::make_mut(&mut block.header).merkle_root = block.transactions.iter().collect();

    Arc::new(block)
}

/// Runs the state's spend checks on `block` against `chain`, then returns the block with the coins
/// it spends.
pub(super) fn contextual(
    block: Arc<Block>,
    chain: &Chain,
    finalized: &FinalizedState,
) -> Result<ContextuallyVerifiedBlock, ValidateContextError> {
    let prepared = block.prepare();
    let spent =
        check::utxo::transparent_spend(&prepared, chain, &chain.spent_utxos, &finalized.db)?;

    Ok(ContextuallyVerifiedBlock::with_block_and_spent_utxos(
        prepared,
        spent,
        DeferredPoolBalanceChange::zero(),
        &Network::Mainnet,
        chain.chain_value_pools,
    )
    .expect("the spent coins are provided"))
}

/// Returns an empty finalized state, a chain with one block, that block, and the legacy coin of
/// [`TRANSFER_VALUE`] that it creates.
///
/// The block spends a coin that no state holds, so it is pushed with that coin supplied.
pub(super) fn fixtures() -> (FinalizedState, Chain, Arc<Block>, transparent::OutPoint) {
    let network = Network::Mainnet;
    let finalized = FinalizedState::new(&Config::ephemeral(), &network)
        .expect("opening an ephemeral database succeeds");

    let template: Arc<Block> = Arc::new(network.test_block(653599, 583999).expect("test vector"));
    let height = template.coinbase_height().expect("the block has a height");
    let chain = Chain::new(
        &network,
        (height - 1).expect("the block is above genesis"),
        NoteCommitmentTrees::default(),
        Default::default(),
        ValueBalance::fake_populated_pool(),
    );

    let funding = transparent::OutPoint {
        hash: transaction::Hash([0xee; 32]),
        index: 0,
    };
    let mut parent = Block::clone(&template);
    parent.transactions.truncate(1);
    parent.transactions.push(Arc::new(v7_transaction(
        vec![legacy_input(funding)],
        vec![legacy_output(1)],
        Vec::new(),
        Vec::new(),
    )));
    let parent = Arc::new(parent);

    let spent = HashMap::from([(
        funding,
        transparent::OrderedUtxo::new(legacy_output(0), Height(1), 1),
    )]);
    let parent_contextual = ContextuallyVerifiedBlock::with_block_and_spent_utxos(
        parent.clone().prepare(),
        spent,
        DeferredPoolBalanceChange::zero(),
        &network,
        chain.chain_value_pools,
    )
    .expect("the spent coin is provided");
    let legacy_coin = transparent::OutPoint {
        hash: parent_contextual.transaction_hashes[1],
        index: 0,
    };
    let chain = chain
        .push(parent_contextual)
        .expect("the block extends the chain");

    (finalized, chain, parent, legacy_coin)
}

#[test]
fn pq_coins_are_created_spent_and_reorged_by_kind() {
    let _init_guard = zebra_test::init();

    let (finalized, before, parent, legacy_coin) = fixtures();

    // A PQ input cannot spend a legacy coin.
    let wrong_kind = child_with(
        &parent,
        vec![v7_transaction(
            Vec::new(),
            Vec::new(),
            vec![pq_input(legacy_coin)],
            vec![transfer_pq_output()],
        )],
    );
    assert!(matches!(
        contextual(wrong_kind, &before, &finalized),
        Err(ValidateContextError::TransparentSpendKindMismatch {
            outpoint,
            pq_input: true,
        }) if outpoint == legacy_coin
    ));

    // A legacy input moves the legacy coin into a PQ output. The transaction has no legacy
    // outputs, so the PQ output is output 0.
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
    let pq_coin = transparent::OutPoint {
        hash: contextual_a.transaction_hashes[1],
        index: 0,
    };
    let after_a = before
        .clone()
        .push(contextual_a.clone())
        .expect("the block extends the chain");
    let created = after_a
        .created_utxo(&pq_coin)
        .expect("the PQ coin is unspent");
    assert_eq!(created.pq_output(), Some(transfer_pq_output()));

    // The PQ coin stays in the transparent chain value pool: moving the same value into a legacy
    // output leaves the same pools.
    let legacy_create = child_with(
        &parent,
        vec![v7_transaction(
            vec![legacy_input(legacy_coin)],
            vec![legacy_output(2)],
            Vec::new(),
            Vec::new(),
        )],
    );
    let after_legacy = before
        .clone()
        .push(contextual(legacy_create, &before, &finalized).expect("valid spend"))
        .expect("the block extends the chain");
    assert_eq!(after_a.chain_value_pools, after_legacy.chain_value_pools);

    // A legacy input cannot spend the PQ coin.
    let legacy_spend = child_with(
        &block_a,
        vec![v7_transaction(
            vec![legacy_input(pq_coin)],
            vec![legacy_output(3)],
            Vec::new(),
            Vec::new(),
        )],
    );
    assert!(matches!(
        contextual(legacy_spend, &after_a, &finalized),
        Err(ValidateContextError::TransparentSpendKindMismatch {
            outpoint,
            pq_input: false,
        }) if outpoint == pq_coin
    ));

    // A coinbase coin spent into PQ outputs alone is not shielded, so it is refused.
    let coinbase_coin = transparent::OutPoint {
        hash: contextual_a.transaction_hashes[0],
        index: 0,
    };
    let unshielded = child_with(
        &block_a,
        vec![v7_transaction(
            vec![legacy_input(coinbase_coin)],
            Vec::new(),
            Vec::new(),
            vec![transfer_pq_output()],
        )],
    );
    assert!(matches!(
        contextual(unshielded, &after_a, &finalized),
        Err(ValidateContextError::UnshieldedTransparentCoinbaseSpend { outpoint })
            if outpoint == coinbase_coin
    ));

    // A PQ input can spend the PQ coin, and the chain tracks the spend like a legacy one.
    let pq_spend = child_with(
        &block_a,
        vec![v7_transaction(
            Vec::new(),
            vec![legacy_output(4)],
            vec![pq_input(pq_coin)],
            Vec::new(),
        )],
    );
    let contextual_b = contextual(pq_spend, &after_a, &finalized).expect("valid spend");
    assert!(contextual_b.spent_outputs[&pq_coin].utxo.is_pq());
    let after_b = after_a
        .clone()
        .push(contextual_b)
        .expect("the block extends the chain");
    assert!(after_b.spent_utxos.contains_key(&pq_coin));
    assert!(!after_b.unspent_utxos().contains_key(&pq_coin));

    // A reorg back to the parent removes the PQ coin and its spend.
    let rolled_back = after_b
        .fork(parent.hash())
        .expect("the parent is in the chain");
    assert!(rolled_back.eq_internal_state(&before));
    assert!(rolled_back.created_utxo(&pq_coin).is_none());
    assert!(!rolled_back.spent_utxos.contains_key(&pq_coin));
}

/// The state rejects double spends of a PQ coin by inputs of either kind, in one block and across
/// non-finalized blocks, and a PQ spend of a coin that a later transaction in the block creates.
#[test]
fn pq_and_cross_kind_double_spends_are_rejected_in_block_and_across_blocks() {
    let _init_guard = zebra_test::init();

    let (finalized, before, parent, legacy_coin) = fixtures();

    // Create a PQ coin.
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
    let pq_coin = transparent::OutPoint {
        hash: contextual_a.transaction_hashes[1],
        index: 0,
    };
    let after_a = before
        .push(contextual_a)
        .expect("the block extends the chain");

    let pq_spend = |seed| {
        v7_transaction(
            Vec::new(),
            vec![legacy_output(seed)],
            vec![pq_input(pq_coin)],
            Vec::new(),
        )
    };
    let legacy_spend = |seed| {
        v7_transaction(
            vec![legacy_input(pq_coin)],
            vec![legacy_output(seed)],
            Vec::new(),
            Vec::new(),
        )
    };

    // Two PQ inputs in one block spend the PQ coin.
    let same_block = child_with(&block_a, vec![pq_spend(20), pq_spend(21)]);
    assert!(matches!(
        contextual(same_block, &after_a, &finalized),
        Err(ValidateContextError::DuplicateTransparentSpend {
            outpoint,
            location: "the same block",
        }) if outpoint == pq_coin
    ));

    // A PQ input and then a legacy input in one block spend the PQ coin. The kind check runs
    // before the duplicate check.
    let cross_kind = child_with(&block_a, vec![pq_spend(20), legacy_spend(22)]);
    assert!(matches!(
        contextual(cross_kind, &after_a, &finalized),
        Err(ValidateContextError::TransparentSpendKindMismatch {
            outpoint,
            pq_input: false,
        }) if outpoint == pq_coin
    ));

    // A PQ input spends a PQ coin that a later transaction in the block creates.
    let later_create = v7_transaction(
        Vec::new(),
        Vec::new(),
        vec![pq_input(pq_coin)],
        vec![transfer_pq_output()],
    );
    let later_coin = transparent::OutPoint {
        hash: later_create.hash(),
        index: 0,
    };
    let early_spend = v7_transaction(
        Vec::new(),
        vec![legacy_output(23)],
        vec![pq_input(later_coin)],
        Vec::new(),
    );
    let early = child_with(&block_a, vec![early_spend, later_create]);
    assert!(matches!(
        contextual(early, &after_a, &finalized),
        Err(ValidateContextError::EarlyTransparentSpend { outpoint }) if outpoint == later_coin
    ));

    // Once a block spends the PQ coin, a later block cannot spend it again with either input
    // kind.
    let block_b = child_with(&block_a, vec![pq_spend(20)]);
    let after_b = after_a
        .clone()
        .push(contextual(block_b.clone(), &after_a, &finalized).expect("valid spend"))
        .expect("the block extends the chain");

    for (label, rival) in [
        ("a PQ re-spend", pq_spend(24)),
        ("a legacy re-spend", legacy_spend(25)),
    ] {
        let double_spend = child_with(&block_b, vec![rival]);
        assert!(
            matches!(
                contextual(double_spend, &after_b, &finalized),
                Err(ValidateContextError::DuplicateTransparentSpend {
                    outpoint,
                    location: "the non-finalized chain",
                }) if outpoint == pq_coin
            ),
            "{label} must fail as a duplicate spend"
        );
    }
}

/// A coin kind mismatch is invalid on every chain, so the peer that sent the block gets the
/// highest misbehaviour score.
#[test]
fn a_coin_kind_mismatch_scores_the_peer_100() {
    let _init_guard = zebra_test::init();

    let error = ValidateContextError::TransparentSpendKindMismatch {
        outpoint: transparent::OutPoint {
            hash: transaction::Hash([1; 32]),
            index: 0,
        },
        pq_input: true,
    };

    assert_eq!(error.misbehavior_score(), 100);
}
