//! NU8 activation tests of V7 transactions ([ZIP 248]) in blocks, using the real semantic block
//! and transaction verifiers.
//!
//! [ZIP 248]: https://zips.z.cash/zip-0248

use std::{collections::HashMap, sync::Arc, time::Duration};

use tower::{service_fn, ServiceExt};

use zebra_chain::{
    amount::{Amount, DeferredPoolBalanceChange},
    block::{self, Block, Height},
    parameters::{
        subsidy::{block_subsidy, nsm_reissuance_is_active, SubsidyError},
        Network, NetworkUpgrade,
    },
    serialization::ZcashDeserializeInto,
    transaction::{Hash, LockTime, Transaction, TransparentSigningKey},
    transparent,
    value_balance::ValueBalance,
};

use crate::{
    block::{Request, SemanticBlockVerifier, VerifyBlockError},
    error::{BlockError, TransactionError},
    transaction::{
        tests::v7::{
            coinbase, network,
            signatures::{ironwood_shielding_transaction, lock_script, SPENT_VALUE},
            NU8_HEIGHT,
        },
        BlockTxVerifier,
    },
    BoxError,
};

mod value_pools;

/// The last height before NU8, where NU7 is active.
const NU7_HEIGHT: Height = Height(NU8_HEIGHT.0 - 1);

/// The value of each output that the V4, V5 and V6 test transactions spend, in zatoshis.
const SMALL_VALUE: u64 = 10_000;

/// The value of the output that the signed transparent V7 test transaction spends, in zatoshis.
const SIGNED_VALUE: u64 = 1_000_000;

/// The fee that `zcash_primitives` charges, and states, for a V7 transaction with one
/// transparent input and one transparent output, in zatoshis.
const SIGNED_FEE: u64 = 2_000;

/// The outputs that the test transactions spend.
type Utxos = HashMap<transparent::OutPoint, transparent::Utxo>;

/// What the semantic block verifier says about a test block.
#[derive(Debug, PartialEq)]
enum Verdict {
    Accepted,
    /// A block rule rejected the block. Its error can hold a transaction error.
    Block(BlockError),
    /// The transaction verifier rejected a transaction of the block.
    Transaction(TransactionError),
}

fn outpoint(id: u8) -> transparent::OutPoint {
    transparent::OutPoint {
        hash: Hash([id; 32]),
        index: 0,
    }
}

/// Returns an output that an empty unlock script spends.
fn output(value: u64) -> transparent::Output {
    transparent::Output {
        value: value.try_into().unwrap(),
        lock_script: transparent::Script::new(&[0x51]), // OP_TRUE
    }
}

fn input(id: u8) -> transparent::Input {
    transparent::Input::PrevOut {
        outpoint: outpoint(id),
        unlock_script: transparent::Script::new(&[]),
        sequence: u32::MAX,
    }
}

fn utxo(output: transparent::Output) -> transparent::Utxo {
    transparent::Utxo::new(output, Height(1), false)
}

/// Returns a transaction of `version`, which is 4, 5 or 6, for the NU8 activation block. It
/// spends the [`SMALL_VALUE`] output numbered `version` and pays `fee`.
fn transaction_before_v7(version: u8, fee: u64) -> Arc<Transaction> {
    let inputs = vec![input(version)];
    let outputs = vec![output(SMALL_VALUE - fee)];
    let (lock_time, expiry_height) = (LockTime::unlocked(), Height(NU8_HEIGHT.0 + 1));
    let nu8 = NetworkUpgrade::Nu8;

    let transaction = match version {
        4 => Transaction::test_v4(inputs, outputs, lock_time, expiry_height),
        5 => Transaction::test_v5(nu8, inputs, outputs, lock_time, expiry_height),
        _ => Transaction::test_v6(nu8, inputs, outputs, lock_time, expiry_height),
    };
    assert_eq!(transaction.version(), u32::from(version));

    Arc::new(transaction)
}

/// Returns the block with `transactions`, on top of the genesis block of `network`.
fn block_with(network: &Network, transactions: Vec<Arc<Transaction>>) -> Arc<Block> {
    // Regtest checks no proof of work, so the genesis block's header is valid at any height.
    let genesis = block::genesis::regtest_genesis_block();
    assert_eq!(genesis.hash(), network.genesis_hash());
    let mut header = *genesis.header;
    header.previous_block_hash = genesis.hash();
    header.merkle_root = transactions.iter().map(|tx| tx.hash()).collect();

    Arc::new(Block {
        header: Arc::new(header),
        transactions,
    })
}

/// Returns the block at `height` with `transactions` after a V5 coinbase transaction, which
/// claims the block subsidy and `miner_fees`.
fn block_at(
    network: &Network,
    height: Height,
    miner_fees: u64,
    mut transactions: Vec<Arc<Transaction>>,
) -> Arc<Block> {
    let claimed =
        (block_subsidy(height, network).unwrap() + Amount::try_from(miner_fees).unwrap()).unwrap();
    let coinbase = Transaction::test_v5(
        NetworkUpgrade::current(network, height),
        vec![transparent::Input::Coinbase {
            height,
            data: vec![0],
            sequence: u32::MAX,
        }],
        vec![transparent::Output {
            value: claimed,
            lock_script: transparent::Script::new(&[0x51]),
        }],
        LockTime::unlocked(),
        height,
    );
    transactions.insert(0, Arc::new(coinbase));

    block_with(network, transactions)
}

/// Returns the verdict of the semantic block verifier, with the real transaction verifier, for
/// `block` when the chain holds `utxos`.
async fn verify(network: &Network, block: &Arc<Block>, utxos: &Utxos) -> Verdict {
    // Only the chain is a stub: it has the spent outputs, and takes any block that passes every
    // semantic check, with its scripts, proofs and signatures.
    let utxos = Arc::new(utxos.clone());
    let state = service_fn(move |request| {
        let utxos = utxos.clone();

        async move {
            Ok::<_, BoxError>(match request {
                zebra_state::Request::KnownBlock(_) => zebra_state::Response::KnownBlock(None),
                zebra_state::Request::MiningCandidate(_) => {
                    zebra_state::Response::MiningCandidate(None)
                }
                zebra_state::Request::AwaitUtxo(outpoint) => zebra_state::Response::Utxo(
                    utxos
                        .get(&outpoint)
                        .unwrap_or_else(|| panic!("unexpected spent outpoint: {outpoint:?}"))
                        .clone(),
                ),
                zebra_state::Request::CommitSemanticallyVerifiedBlock(block) => {
                    zebra_state::Response::Committed(block.hash)
                }
                other => panic!("unexpected state request: {other:?}"),
            })
        }
    });
    let transactions = BlockTxVerifier::new(network, state.clone());
    let transactions = tower::buffer::Buffer::new(transactions, 1);

    let result = tokio::time::timeout(
        Duration::from_secs(60),
        SemanticBlockVerifier::new(network, state, transactions)
            .oneshot(Request::Commit(block.clone())),
    )
    .await
    .expect("semantic block verification must finish within the timeout");

    match result {
        Ok(hash) => {
            assert_eq!(hash, block.hash());
            Verdict::Accepted
        }
        Err(VerifyBlockError::Block { source }) => Verdict::Block(source),
        Err(VerifyBlockError::Transaction(error)) => Verdict::Transaction(error),
        Err(error) => panic!("unexpected block verification error: {error:?}"),
    }
}

/// Returns the fee that `transaction` states, in zatoshis.
fn stated_fee(transaction: &Transaction) -> Option<u64> {
    transaction.value_pool_deltas().fee().map(u64::from)
}

/// From NU8, a block with a V5 coinbase transaction can have V5, V6 and V7 transactions, but no
/// V4 transaction. Before NU8, a block with a V7 transaction is rejected by the block's branch ID
/// rule.
#[tokio::test(flavor = "multi_thread")]
async fn nu8_semantic_block_transaction_versions() {
    use NetworkUpgrade::{Nu7, Nu8};

    let _init_guard = zebra_test::init();
    let network = network();
    assert_eq!(NetworkUpgrade::current(&network, NU7_HEIGHT), Nu7);
    assert_eq!(NetworkUpgrade::current(&network, NU8_HEIGHT), Nu8);

    let key = TransparentSigningKey::random();
    let signed_output = transparent::Output::new(
        SIGNED_VALUE.try_into().unwrap(),
        key.address(network.kind()).script(),
    );
    let v7_nu8 = Transaction::signed_transparent_v7(
        &network,
        NU8_HEIGHT,
        &key,
        &[(outpoint(7), signed_output.clone())],
        &[],
    )
    .unwrap();
    assert_eq!(v7_nu8.version(), 7);
    assert_eq!(stated_fee(&v7_nu8), Some(SIGNED_FEE));
    let v7_nu8 = Arc::new(v7_nu8);
    // From NU7, the miner gets the fees that are not burned: 40% of them.
    let v7_miner_fee = SIGNED_FEE * 4 / 10;

    let utxos: Utxos = [4, 5, 6]
        .map(|id| (outpoint(id), utxo(output(SMALL_VALUE))))
        .into_iter()
        .chain([(outpoint(7), utxo(signed_output.clone()))])
        .collect();

    let wrong_branch_id = || Verdict::Block(BlockError::WrongTransactionConsensusBranchId);
    // A block's height, its transaction after the coinbase transaction, the fee that its
    // coinbase transaction claims, and the verdict.
    for (name, height, transaction, miner_fee, expected) in [
        (
            "V4 at NU8",
            NU8_HEIGHT,
            transaction_before_v7(4, 0),
            0,
            Verdict::Transaction(TransactionError::UnsupportedByNetworkUpgrade(4, Nu8)),
        ),
        (
            "V5 at NU8",
            NU8_HEIGHT,
            transaction_before_v7(5, 0),
            0,
            Verdict::Accepted,
        ),
        (
            "V6 at NU8",
            NU8_HEIGHT,
            transaction_before_v7(6, 0),
            0,
            Verdict::Accepted,
        ),
        (
            "V7 at NU8",
            NU8_HEIGHT,
            v7_nu8.clone(),
            v7_miner_fee,
            Verdict::Accepted,
        ),
        (
            "V7 with the NU8 branch ID before NU8",
            NU7_HEIGHT,
            v7_nu8,
            v7_miner_fee,
            wrong_branch_id(),
        ),
    ] {
        let block = block_at(&network, height, miner_fee, vec![transaction]);

        assert_eq!(verify(&network, &block, &utxos).await, expected, "{name}");
    }
}

/// A block with a V7 transaction that has a coinbase bundle is rejected, because Zebra has no
/// rules for a V7 coinbase transaction yet. After the block's coinbase transaction, the block
/// rule for V7 coinbase transactions rejects it. As the block's only transaction, it gives the
/// block no height: only the input of a coinbase transaction before V7 has one.
#[tokio::test(flavor = "multi_thread")]
async fn nu8_block_with_v7_coinbase_bundle_is_rejected() {
    let _init_guard = zebra_test::init();
    let network = network();

    let (v7_coinbase, library_verdict) = coinbase(&[]).build();
    assert_eq!(library_verdict, Ok(()));
    assert_eq!(v7_coinbase.version(), 7);
    assert!(v7_coinbase.coinbase_bundle().is_some());
    assert!(v7_coinbase.is_coinbase());

    let later = block_at(&network, NU8_HEIGHT, 0, vec![v7_coinbase.clone()]);
    assert_eq!(
        verify(&network, &later, &Utxos::new()).await,
        Verdict::Block(BlockError::Transaction(
            TransactionError::V7CoinbaseNotSupported
        )),
    );

    let first = block_with(&network, vec![v7_coinbase]);
    assert_eq!(
        verify(&network, &first, &Utxos::new()).await,
        Verdict::Block(BlockError::MissingHeight(first.hash())),
    );
}

/// A block at NU8 with a V5 coinbase transaction and V5, V6 and V7 transactions is accepted when
/// its coinbase transaction claims the miner's part of the fees that the transactions pay, and
/// rejected when it claims one zatoshi more or less. The fee total and the chain value pool
/// change that the state computes for the block are the sums worked out below.
///
/// One V7 transaction is transparent, and the other one moves value from the transparent pool to
/// the Ironwood pool. Both are built and signed by `zcash_primitives`, and the second one has a
/// proof.
///
/// It runs on the shared runtime because it reaches the Halo2 verifier, whose batch worker lives
/// on the runtime that first uses it.
#[test]
fn nu8_block_fees_and_value_pool_change_count_v7_transactions() {
    /// The fees of the V5 and the V6 transaction, in zatoshis.
    const V5_FEE: u64 = 700;
    const V6_FEE: u64 = 300;

    /// The fee that `zcash_primitives` charges, and states, for a V7 transaction with one
    /// transparent input and two Ironwood actions, in zatoshis.
    const SHIELDING_FEE: u64 = 3_000;

    /// All the fees of the block: 700 + 300 + 2,000 + 3,000.
    const FEES: u64 = 6_000;

    /// From NU7, 60% of the fees are burned, and the miner gets the rest.
    const BURNED_FEES: u64 = 3_600;
    const MINER_FEES: u64 = 2_400;

    let _init_guard = zebra_test::init();
    let network = network();
    // Before that height, the semantic block verifier checks the coinbase transaction's claim.
    assert!(!nsm_reissuance_is_active(NU8_HEIGHT, &network));

    let key = TransparentSigningKey::random();
    let signed_output = transparent::Output::new(
        SIGNED_VALUE.try_into().unwrap(),
        key.address(network.kind()).script(),
    );
    let transparent_v7 = Transaction::signed_transparent_v7(
        &network,
        NU8_HEIGHT,
        &key,
        &[(outpoint(7), signed_output.clone())],
        &[],
    )
    .unwrap();

    let mut shielding_v7 = Vec::new();
    ironwood_shielding_transaction(SHIELDING_FEE)
        .write(&mut shielding_v7)
        .unwrap();
    let shielding_v7: Arc<Transaction> = shielding_v7.zcash_deserialize_into().unwrap();
    let shielded_output = transparent::Output::new(
        SPENT_VALUE.try_into().unwrap(),
        transparent::Script::new(&lock_script().0 .0),
    );
    let [shielded_outpoint] = shielding_v7.spent_outpoints().collect::<Vec<_>>()[..] else {
        panic!("the shielding transaction spends one output");
    };

    for (transaction, fee) in [
        (&transparent_v7, SIGNED_FEE),
        (shielding_v7.as_ref(), SHIELDING_FEE),
    ] {
        assert_eq!(transaction.version(), 7);
        assert_eq!(stated_fee(transaction), Some(fee));
    }
    assert_eq!(V5_FEE + V6_FEE + SIGNED_FEE + SHIELDING_FEE, FEES);
    assert_eq!(BURNED_FEES + MINER_FEES, FEES);

    let transactions = vec![
        transaction_before_v7(5, V5_FEE),
        transaction_before_v7(6, V6_FEE),
        Arc::new(transparent_v7),
        shielding_v7,
    ];
    let utxos: Utxos = [
        (outpoint(5), utxo(output(SMALL_VALUE))),
        (outpoint(6), utxo(output(SMALL_VALUE))),
        (outpoint(7), utxo(signed_output)),
        (shielded_outpoint, utxo(shielded_output)),
    ]
    .into();

    zebra_test::MULTI_THREADED_RUNTIME.block_on(async {
        let invalid_miner_fees = || {
            Verdict::Block(BlockError::Transaction(TransactionError::Subsidy(
                SubsidyError::InvalidMinerFees,
            )))
        };
        for (claimed, expected) in [
            (MINER_FEES, Verdict::Accepted),
            (MINER_FEES + 1, invalid_miner_fees()),
            (MINER_FEES - 1, invalid_miner_fees()),
        ] {
            let block = block_at(&network, NU8_HEIGHT, claimed, transactions.clone());

            assert_eq!(
                verify(&network, &block, &utxos).await,
                expected,
                "the coinbase transaction claims {claimed} zatoshis of fees"
            );
        }
    });

    // The state computes the fees and the pool changes of a block with this function, from the
    // outputs that the block spends. No funding stream pays into a lockbox on this network.
    let block = block_at(&network, NU8_HEIGHT, MINER_FEES, transactions);
    let (pool_change, fees) = block
        .chain_value_pool_change_and_fees(
            &utxos,
            DeferredPoolBalanceChange::zero(),
            &network,
            ValueBalance::zero(),
        )
        .unwrap();
    assert_eq!(fees, Some(FEES.try_into().unwrap()));

    // The coinbase transaction adds the subsidy and the miner's fees to the transparent pool.
    // Each transaction takes its fee from it, and the last one also takes the value that it
    // shields: the output that it spends, less its fee.
    let subsidy = block_subsidy(NU8_HEIGHT, &network).unwrap().zatoshis();
    let (miner_fees, fees) = (
        i64::try_from(MINER_FEES).unwrap(),
        i64::try_from(FEES).unwrap(),
    );
    let shielded = i64::try_from(SPENT_VALUE - SHIELDING_FEE).unwrap();
    let transparent = subsidy + miner_fees - fees - shielded;
    let burned = i64::try_from(BURNED_FEES).unwrap();
    assert_eq!(transparent + shielded + burned, subsidy);

    // The change of each pool, in the order: transparent, Sprout, Sapling, Orchard, Ironwood,
    // the lockbox, and the burned fees.
    assert_eq!(
        [
            pool_change.transparent_amount(),
            pool_change.sprout_amount(),
            pool_change.sapling_amount(),
            pool_change.orchard_amount(),
            pool_change.ironwood_amount(),
            pool_change.deferred_amount(),
            pool_change.nsm_amount(),
        ]
        .map(|amount| amount.zatoshis()),
        [transparent, 0, 0, 0, shielded, 0, burned],
    );
}
