//! NU8 activation tests of V7 transactions ([ZIP 248]) in blocks, using the real semantic block
//! and transaction verifiers.
//!
//! [ZIP 248]: https://zips.z.cash/zip-0248

use std::{collections::HashMap, sync::Arc, time::Duration};

use tower::{service_fn, ServiceExt};

use zcash_primitives::transaction::V7ConsensusError;
use zcash_transparent::bundle::OutPoint as NullableOutPoint;

use zebra_chain::{
    amount::{Amount, DeferredPoolBalanceChange, NonNegative},
    block::{self, Block, Height},
    parameters::{
        subsidy::{
            block_subsidy, funding_stream_values, miner_fees_are_valid, nsm_reissuance_is_active,
            subsidy_is_valid, CoinbaseTransactionError,
            FundingStreamReceiver::{self, Deferred},
            SubsidyError,
        },
        testnet::{
            ConfiguredActivationHeights, ConfiguredFundingStreamRecipient,
            ConfiguredFundingStreams, RegtestParameters,
        },
        Network, NetworkUpgrade,
    },
    serialization::{ZcashDeserializeInto, ZcashSerialize},
    transaction::{Hash, LockTime, Transaction, TransparentSigningKey, V7Coinbase},
    transparent,
    value_balance::ValueBalance,
};

use crate::{
    block::{check::coinbase_is_first, Request, SemanticBlockVerifier, VerifyBlockError},
    error::{BlockError, TransactionError},
    transaction::{
        check::coinbase_outputs_are_decryptable,
        tests::v7::{
            coinbase_bundle_stating, coinbase_stating, network, null_input_spend,
            signatures::{ironwood_shielding_transaction, lock_script, SPENT_VALUE},
            NU8_HEIGHT,
        },
        BlockTxVerifier,
    },
    BoxError,
};

mod coinbase_attacks;
mod coinbase_chain;
mod value_pools;
mod vectors;

/// The last height before NU8, where NU7 is active.
const NU7_HEIGHT: Height = Height(NU8_HEIGHT.0 - 1);

/// The value of each output that the V4, V5 and V6 test transactions spend, in zatoshis.
const SMALL_VALUE: u64 = 10_000;

/// The value of the output that the signed transparent V7 test transaction spends, in zatoshis.
const SIGNED_VALUE: u64 = 1_000_000;

/// The fee that `zcash_primitives` charges, and states, for a V7 transaction with one
/// transparent input and one transparent output, in zatoshis.
const SIGNED_FEE: u64 = 2_000;

/// The first height after the funding streams of [`lockbox_network`].
const STREAMS_END: Height = Height(20);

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

/// Returns the network of the transaction tests, with funding streams that pay 12% of the block
/// subsidy into the deferred pool, from NU8 to the height before [`STREAMS_END`].
fn lockbox_network() -> Network {
    network_with_lockboxes(&[(Deferred, 12)])
}

/// Configures the given lockbox shares for the NU8 funding interval.
fn network_with_lockboxes(shares: &[(FundingStreamReceiver, u64)]) -> Network {
    let recipients = shares
        .iter()
        .map(|&(receiver, numerator)| ConfiguredFundingStreamRecipient {
            numerator,
            ..ConfiguredFundingStreamRecipient::new_for(receiver)
        });

    Network::new_regtest(RegtestParameters {
        activation_heights: ConfiguredActivationHeights {
            nu7: Some(5),
            nu8: Some(NU8_HEIGHT.0),
            ..Default::default()
        },
        funding_streams: Some(vec![ConfiguredFundingStreams {
            height_range: Some(NU8_HEIGHT..STREAMS_END),
            recipients: Some(recipients.collect()),
        }]),
        ..Default::default()
    })
}

fn amount(zatoshis: u64) -> Amount<NonNegative> {
    zatoshis
        .try_into()
        .expect("the test values are valid amounts")
}

/// Returns a V5 coinbase transaction for `height` that pays `value` zatoshis to one output.
fn v5_coinbase(network: &Network, height: Height, value: u64) -> Arc<Transaction> {
    Arc::new(Transaction::test_v5(
        NetworkUpgrade::current(network, height),
        vec![transparent::Input::Coinbase {
            height,
            data: vec![0],
            sequence: u32::MAX,
        }],
        vec![output(value)],
        LockTime::unlocked(),
        height,
    ))
}

/// What the V7 coinbase transaction of a test block states.
#[derive(Clone, Debug)]
struct Stated {
    height: Height,
    subsidy: u64,
    /// The lockbox deposits, as a lockbox identifier and a value.
    deposits: Vec<(u64, u64)>,
    /// The total fees of the other transactions in the block.
    fees: u64,
}

impl Stated {
    /// Returns the description of a coinbase transaction that states these values, for
    /// `zcash_primitives` to build. It has no output yet.
    fn coinbase(&self) -> V7Coinbase {
        V7Coinbase {
            height: self.height,
            block_subsidy: amount(self.subsidy),
            lockbox_deposits: self
                .deposits
                .iter()
                .map(|&(id, value)| (id, amount(value)))
                .collect(),
            transaction_fees: amount(self.fees),
            ..Default::default()
        }
    }

    /// Returns the coinbase transaction that `zcash_primitives` builds from these values. It
    /// pays the value that they leave to a new transparent address.
    fn built(&self, network: &Network) -> Arc<Transaction> {
        let mut coinbase = self.coinbase();
        coinbase.transparent_outputs = vec![(
            TransparentSigningKey::random().address(network.kind()),
            coinbase.payout().expect("the stated values leave a payout"),
        )];

        Arc::new(
            Transaction::v7_coinbase(network, &coinbase)
                .expect("zcash_primitives builds the test coinbase"),
        )
    }

    /// Returns the coinbase transaction that `zcash_primitives` builds from these values. It
    /// pays the value that they leave to an Ironwood address, encrypted to
    /// `outgoing_viewing_key`, with a real proof and real signatures.
    fn built_with_ironwood_payout(
        &self,
        network: &Network,
        outgoing_viewing_key: [u8; 32],
    ) -> Arc<Transaction> {
        let key = orchard::keys::SpendingKey::from_bytes([1; 32]).expect("the key is valid");
        let address = orchard::keys::FullViewingKey::from(&key)
            .address_at(0u32, orchard::keys::Scope::External);

        let mut coinbase = self.coinbase();
        coinbase.ironwood_outputs = vec![(
            address,
            coinbase.payout().expect("the stated values leave a payout"),
        )];
        coinbase.outgoing_viewing_key = outgoing_viewing_key;

        Arc::new(
            Transaction::v7_coinbase(network, &coinbase)
                .expect("zcash_primitives builds the test coinbase"),
        )
    }

    /// Returns a coinbase transaction that states these values and that `zcash_primitives`
    /// does not build, with what that library says about its rules. It also spends `inputs`.
    fn made(
        &self,
        inputs: &[NullableOutPoint],
    ) -> (Arc<Transaction>, Result<(), V7ConsensusError>) {
        let bundle = coinbase_bundle_stating(self.height, self.subsidy, &self.deposits);

        coinbase_stating(bundle, self.fees, inputs).build()
    }
}

/// Returns the result of the two subsidy checks of `zebra-chain` for `block`, whose other
/// transactions pay `fees` zatoshis. The block verifier runs the first check before it verifies
/// the transactions, and the second one after it.
fn subsidy_checks(network: &Network, block: &Block, fees: u64) -> Result<(), SubsidyError> {
    let height = block
        .coinbase_height()
        .expect("the test block has a height");
    let subsidy = block_subsidy(height, network).expect("the test heights have a subsidy");

    let result = subsidy_is_valid(block, network, subsidy).and_then(|lockbox_change| {
        miner_fees_are_valid(
            &block.transactions[0],
            height,
            amount(fees),
            subsidy,
            lockbox_change,
            network,
        )
    });

    match result {
        Ok(()) => Ok(()),
        Err(CoinbaseTransactionError::Subsidy(error)) => Err(error),
        Err(error) => panic!("unexpected coinbase error: {error:?}"),
    }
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

/// A block has one coinbase transaction, which is its first transaction. From NU8, that is a
/// V7 transaction with a coinbase bundle, or a transaction of an earlier version with a null
/// prevout. A second transaction with a coinbase bundle is rejected, even if it follows every
/// rule of a V7 coinbase transaction: it would create value.
///
/// Each block goes through the semantic block verifier and through `coinbase_is_first`.
#[tokio::test(flavor = "multi_thread")]
async fn nu8_block_has_one_coinbase_transaction_in_first_position() {
    let _init_guard = zebra_test::init();
    let network = lockbox_network();

    let subsidy = u64::from(block_subsidy(NU8_HEIGHT, &network).unwrap());
    let deferred = subsidy * 12 / 100;
    let stated = Stated {
        height: NU8_HEIGHT,
        subsidy,
        deposits: vec![(0, deferred)],
        fees: 0,
    };

    // Two coinbase transactions that follow every rule. They pay different addresses.
    let (v7_coinbase, second_v7_coinbase) = (stated.built(&network), stated.built(&network));
    assert_ne!(v7_coinbase.hash(), second_v7_coinbase.hash());
    let v5_coinbase = v5_coinbase(&network, NU8_HEIGHT, subsidy - deferred);

    let (bundle_and_null_input, library_verdict) = stated.made(&[NullableOutPoint::NULL]);
    let transparent_inputs = V7ConsensusError::CoinbaseTransparentInputs { tx_in_count: 1 };
    assert_eq!(library_verdict, Err(transparent_inputs.clone()));

    let (null_input, library_verdict) = null_input_spend().build();
    assert_eq!(library_verdict, Err(V7ConsensusError::NullPrevout));

    let above_max_height = Height(Height::MAX.0 + 1);
    let unsupported_height =
        Arc::new(Transaction::smallest_v7_coinbase(&network, above_max_height).unwrap());

    for coinbase in [
        &v7_coinbase,
        &second_v7_coinbase,
        &bundle_and_null_input,
        &unsupported_height,
    ] {
        assert_eq!(coinbase.version(), 7);
        assert!(coinbase.coinbase_bundle().is_some());
        assert!(coinbase.is_coinbase());
    }
    assert_eq!(null_input.version(), 7);
    assert!(!null_input.is_coinbase());

    let after_first = || BlockError::Transaction(TransactionError::CoinbaseAfterFirst);
    let no_coinbase = block_with(&network, vec![null_input.clone()]);
    let no_height = block_with(&network, vec![unsupported_height]);

    // A block, the verdict of the block verifier, and the error of `coinbase_is_first`, if
    // that is another one.
    let cases: Vec<(&str, Arc<Block>, Verdict, Option<BlockError>)> = vec![
        (
            "a V7 coinbase",
            block_with(&network, vec![v7_coinbase.clone()]),
            Verdict::Accepted,
            None,
        ),
        (
            "a V5 coinbase",
            block_with(&network, vec![v5_coinbase.clone()]),
            Verdict::Accepted,
            None,
        ),
        (
            "a V7 coinbase, then a second V7 coinbase",
            block_with(
                &network,
                vec![v7_coinbase.clone(), second_v7_coinbase.clone()],
            ),
            Verdict::Block(after_first()),
            None,
        ),
        (
            "a V5 coinbase, then a V7 coinbase",
            block_with(&network, vec![v5_coinbase.clone(), second_v7_coinbase]),
            Verdict::Block(after_first()),
            None,
        ),
        (
            "a V7 coinbase, then a V7 transaction with a coinbase bundle and a null prevout",
            block_with(
                &network,
                vec![v7_coinbase.clone(), bundle_and_null_input.clone()],
            ),
            Verdict::Block(after_first()),
            None,
        ),
        (
            "a V7 coinbase, then a V7 transaction with a null prevout",
            block_with(&network, vec![v7_coinbase, null_input]),
            Verdict::Block(after_first()),
            None,
        ),
        (
            // It is a coinbase transaction in first position, which breaks a V7 rule.
            "a V7 transaction with a coinbase bundle and a null prevout",
            block_with(&network, vec![bundle_and_null_input]),
            Verdict::Transaction(TransactionError::V7ConsensusRule(
                transparent_inputs.to_string(),
            )),
            None,
        ),
        (
            // It is not a coinbase transaction, so the block has no height. The block verifier
            // reads the height first.
            "a V7 transaction with a null prevout and no coinbase bundle",
            no_coinbase.clone(),
            Verdict::Block(BlockError::MissingHeight(no_coinbase.hash())),
            Some(BlockError::Transaction(TransactionError::CoinbasePosition)),
        ),
        (
            "a V7 coinbase that states a height above the maximum",
            no_height.clone(),
            Verdict::Block(BlockError::MissingHeight(no_height.hash())),
            None,
        ),
    ];

    for (name, block, verdict, position_error) in cases {
        let position_error = position_error.or(match &verdict {
            Verdict::Block(error) => Some(error.clone()),
            Verdict::Accepted | Verdict::Transaction(_) => None,
        });
        // Both results are compared at once, so that a failure shows both.
        assert_eq!(
            (
                coinbase_is_first(&block).map(|_coinbase| ()),
                verify(&network, &block, &Utxos::new()).await,
            ),
            (position_error.map_or(Ok(()), Err), verdict),
            "{name}"
        );
    }
}

/// A block with a V7 coinbase transaction is accepted from NU8 when the coinbase states the
/// block's subsidy, the lockbox deposit of the funding stream, and the total fees
/// of the other transactions. It is rejected with the error of the wrong value when one of them
/// is wrong, also when the coinbase's outputs are the ones of a valid coinbase.
///
/// A V5 coinbase transaction, which states none of these values, is still accepted from NU8.
///
/// Each block goes through the semantic block verifier, and through the two subsidy checks of
/// `zebra-chain` that it calls. The coinbase transactions are built by `zcash_primitives`,
/// except the one that the library refuses to build.
///
/// It runs on the shared runtime because it reaches the Halo2 verifier, whose batch worker lives
/// on the runtime that first uses it.
#[test]
fn nu8_block_with_v7_coinbase_states_its_subsidy_deposits_and_fees() {
    /// The fees of the V5 and the V6 transaction, in zatoshis.
    const V5_FEE: u64 = 3;
    const V6_FEE: u64 = 2;

    /// All the fees of a block with the three test transactions: 3 + 2 + 2,000.
    const FEES: u64 = 2_005;

    /// From NU7, 60% of the fees are burned, rounded down, and the miner gets the rest.
    const BURNED_FEES: u64 = 1_203;
    const MINER_FEES: u64 = 802;

    let _init_guard = zebra_test::init();
    let network = lockbox_network();
    let last_stream_height = Height(STREAMS_END.0 - 1);
    // Before that height, the semantic block verifier checks the subsidy and the fees.
    assert!(!nsm_reissuance_is_active(STREAMS_END, &network));
    assert_eq!(V5_FEE + V6_FEE + SIGNED_FEE, FEES);
    assert_eq!(FEES * 6 / 10, BURNED_FEES);
    assert_eq!(BURNED_FEES + MINER_FEES, FEES);

    // The subsidy is the same at each test height, and the funding stream pays the
    // lockbox up to the last height before `STREAMS_END`.
    let subsidy = u64::from(block_subsidy(NU8_HEIGHT, &network).unwrap());
    let deferred = subsidy * 12 / 100;
    assert!(deferred > 0);
    for height in [NU8_HEIGHT, last_stream_height, STREAMS_END] {
        assert_eq!(block_subsidy(height, &network).unwrap(), amount(subsidy));

        let streams = funding_stream_values(height, &network, amount(subsidy)).unwrap();
        if height < STREAMS_END {
            let expected = [(Deferred, amount(deferred))];
            assert_eq!(streams, HashMap::from(expected), "{height:?}");
        } else {
            assert!(streams.is_empty());
        }
    }

    // Three transactions that pay 2,005 zatoshis of fees.
    let key = TransparentSigningKey::random();
    let signed_output = transparent::Output::new(
        SIGNED_VALUE.try_into().unwrap(),
        key.address(network.kind()).script(),
    );
    let signed_v7 = Transaction::signed_transparent_v7(
        &network,
        NU8_HEIGHT,
        &key,
        &[(outpoint(7), signed_output.clone())],
        &[],
    )
    .unwrap();
    assert_eq!(stated_fee(&signed_v7), Some(SIGNED_FEE));
    let transactions = vec![
        transaction_before_v7(5, V5_FEE),
        transaction_before_v7(6, V6_FEE),
        Arc::new(signed_v7),
    ];
    let utxos: Utxos = [
        (outpoint(5), utxo(output(SMALL_VALUE))),
        (outpoint(6), utxo(output(SMALL_VALUE))),
        (outpoint(7), utxo(signed_output)),
    ]
    .into();

    // What a valid coinbase states at NU8, in a block without and with the transactions.
    let valid = Stated {
        height: NU8_HEIGHT,
        subsidy,
        deposits: vec![(0, deferred)],
        fees: 0,
    };
    let valid_with_fees = Stated {
        fees: FEES,
        ..valid.clone()
    };
    let with_deposits = |deposits: &[(u64, u64)]| Stated {
        deposits: deposits.to_vec(),
        ..valid.clone()
    };
    let with_fees = |fees| Stated {
        fees,
        ..valid.clone()
    };
    let at = |height, deposits: &[(u64, u64)]| Stated {
        height,
        ..with_deposits(deposits)
    };

    // A coinbase transaction, and whether its block has the three transactions.
    let block_of = |coinbase: Arc<Transaction>, with_transactions: bool| {
        let mut block_transactions = vec![coinbase];
        if with_transactions {
            block_transactions.extend(transactions.clone());
        }

        block_with(&network, block_transactions)
    };
    let alone = |stated: Stated| block_of(stated.built(&network), false);
    let with_transactions = |stated: Stated| block_of(stated.built(&network), true);
    let rejected =
        |error| Verdict::Block(BlockError::Transaction(TransactionError::Subsidy(error)));
    use SubsidyError::{
        CoinbaseFeesMismatch as Fees, CoinbaseLockboxDepositsMismatch as Deposits,
        CoinbaseSubsidyMismatch as Subsidy,
    };

    // These coinbase transactions have the outputs of a valid one: only what they state is
    // wrong.
    let subsidy_and_deposit_one_more = Stated {
        subsidy: subsidy + 1,
        ..with_deposits(&[(0, deferred + 1)])
    };
    let wrong_lockbox = with_deposits(&[(1, deferred)]);
    let fees_one_less = with_fees(FEES - 1);
    for (balanced, valid) in [
        (&subsidy_and_deposit_one_more, &valid),
        (&wrong_lockbox, &valid),
        (&fees_one_less, &valid_with_fees),
    ] {
        assert_eq!(
            balanced.coinbase().payout().unwrap(),
            valid.coinbase().payout().unwrap()
        );
    }

    // `zcash_primitives` does not build a coinbase with an unassigned lockbox identifier.
    let unassigned_lockbox = with_deposits(&[(2, deferred)]);
    let (unassigned_lockbox_coinbase, library_verdict) = unassigned_lockbox.made(&[]);
    let unassigned_lockbox_error = library_verdict.expect_err("the lockbox is not assigned");
    assert!(matches!(
        unassigned_lockbox_error,
        V7ConsensusError::UnregisteredLockboxId { .. }
    ));

    // An Ironwood payout, encrypted to the all-zero outgoing viewing key that ZIP 213 requires
    // for a shielded coinbase output, and to another key.
    let ironwood_payout = valid.built_with_ironwood_payout(&network, [0; 32]);
    let wrong_viewing_key = valid.built_with_ironwood_payout(&network, [1; 32]);
    for (coinbase, decryptable) in [
        (&ironwood_payout, Ok(())),
        (
            &wrong_viewing_key,
            Err(TransactionError::CoinbaseOutputsNotDecryptable),
        ),
    ] {
        assert!(coinbase.outputs().is_empty());
        assert_eq!(
            coinbase_outputs_are_decryptable(coinbase, &network, NU8_HEIGHT),
            decryptable
        );
    }

    // The coinbase with the Ironwood payout, with one bit of its binding signature flipped.
    // The transaction ID doesn't commit to the signature.
    let broken_signature: Arc<Transaction> = {
        let bundle = ironwood_payout.ironwood_bundle().unwrap();
        let signature = <[u8; 64]>::from(bundle.authorization().binding_signature());
        let mut bytes = ironwood_payout.zcash_serialize_to_vec().unwrap();
        let position = bytes
            .windows(signature.len())
            .position(|window| window == signature)
            .expect("the transaction has the signature");
        bytes[position + 32] ^= 1;

        bytes.zcash_deserialize_into().unwrap()
    };
    assert_eq!(broken_signature.hash(), ironwood_payout.hash());
    assert_ne!(broken_signature.unmined_id(), ironwood_payout.unmined_id());

    let accepted_with_fees = with_transactions(valid_with_fees.clone());

    // A block, and the verdict of the block verifier. The subsidy checks return the subsidy
    // error of a rejected block, and pass for every other block.
    let cases: Vec<(&str, Arc<Block>, Verdict)> = vec![
        // Accepted.
        (
            "a V7 coinbase alone",
            alone(valid.clone()),
            Verdict::Accepted,
        ),
        (
            "a V7 coinbase with V5, V6 and V7 transactions",
            accepted_with_fees.clone(),
            Verdict::Accepted,
        ),
        (
            "a V5 coinbase with V5, V6 and V7 transactions",
            block_of(
                v5_coinbase(&network, NU8_HEIGHT, subsidy - deferred + MINER_FEES),
                true,
            ),
            Verdict::Accepted,
        ),
        (
            "a V7 coinbase at the last height of the funding streams",
            alone(at(last_stream_height, &[(0, deferred)])),
            Verdict::Accepted,
        ),
        (
            "a V7 coinbase without deposits after the funding streams",
            alone(at(STREAMS_END, &[])),
            Verdict::Accepted,
        ),
        (
            "a V7 coinbase with an Ironwood payout",
            block_of(ironwood_payout, false),
            Verdict::Accepted,
        ),
        // Rejected for the subsidy that the coinbase states.
        (
            "the stated subsidy and the deposit are one zatoshi more",
            alone(subsidy_and_deposit_one_more),
            rejected(Subsidy),
        ),
        (
            "the stated subsidy is one zatoshi less",
            alone(Stated {
                subsidy: subsidy - 1,
                ..valid.clone()
            }),
            rejected(Subsidy),
        ),
        // Rejected for the deposits that the coinbase states.
        (
            "the deposit is into the second lockbox, which has no funding stream",
            alone(wrong_lockbox),
            rejected(Deposits),
        ),
        (
            "the deposit is one zatoshi more",
            alone(with_deposits(&[(0, deferred + 1)])),
            rejected(Deposits),
        ),
        ("no deposit", alone(with_deposits(&[])), rejected(Deposits)),
        (
            "a deposit into an unassigned lockbox",
            block_of(unassigned_lockbox_coinbase.clone(), false),
            rejected(Deposits),
        ),
        (
            "a deposit after the funding streams",
            alone(at(STREAMS_END, &[(0, deferred)])),
            rejected(Deposits),
        ),
        (
            "no deposit at the last height of the funding streams",
            alone(at(last_stream_height, &[])),
            rejected(Deposits),
        ),
        // Rejected for the fees that the coinbase states.
        (
            "the stated fees are one zatoshi less, which leaves the miner the same value",
            with_transactions(fees_one_less),
            rejected(Fees),
        ),
        (
            "the stated fees are one zatoshi more",
            with_transactions(with_fees(FEES + 1)),
            rejected(Fees),
        ),
        (
            "no stated fees in a block with fees",
            with_transactions(valid.clone()),
            rejected(Fees),
        ),
        (
            "stated fees in a block without fees",
            alone(with_fees(10)),
            rejected(Fees),
        ),
        // Rejected by another rule.
        (
            "a V7 coinbase with an Ironwood payout to another outgoing viewing key",
            block_of(wrong_viewing_key, false),
            Verdict::Transaction(TransactionError::CoinbaseOutputsNotDecryptable),
        ),
        (
            "a V7 coinbase with an Ironwood payout and a broken binding signature",
            block_of(broken_signature, false),
            Verdict::Transaction(TransactionError::Halo2VerificationFailed),
        ),
    ];

    zebra_test::MULTI_THREADED_RUNTIME.block_on(async {
        for (name, block, verdict) in cases {
            let fees = if block.transactions.len() > 1 {
                FEES
            } else {
                0
            };
            let subsidy_error = match &verdict {
                Verdict::Block(BlockError::Transaction(TransactionError::Subsidy(error))) => {
                    Err(error.clone())
                }
                _ => Ok(()),
            };
            // Both results are compared at once, so that a failure shows both.
            assert_eq!(
                (
                    subsidy_checks(&network, &block, fees),
                    verify(&network, &block, &utxos).await,
                ),
                (subsidy_error, verdict),
                "{name}"
            );
        }
    });

    // The transaction verifier rejects the unassigned lockbox identifier too. In a block, the
    // subsidy check comes first.
    assert_eq!(
        crate::transaction::check_block_context_rules(
            &unassigned_lockbox_coinbase,
            &crate::transaction::BlockContext {
                height: NU8_HEIGHT,
                time: chrono::DateTime::<chrono::Utc>::MAX_UTC,
                network_upgrade: NetworkUpgrade::Nu8,
            },
            &network,
        ),
        Err(TransactionError::V7ConsensusRule(
            unassigned_lockbox_error.to_string()
        )),
    );

    // The state computes the pool changes of a block from the lockbox changes that the subsidy
    // check returns, which are the deposits that a valid V7 coinbase states.
    let lockbox_change = subsidy_is_valid(&accepted_with_fees, &network, amount(subsidy)).unwrap();
    assert_eq!(
        lockbox_change,
        DeferredPoolBalanceChange::new(amount(deferred).constrain().unwrap()),
    );
    let (pool_change, fees) = accepted_with_fees
        .chain_value_pool_change_and_fees(&utxos, lockbox_change, &network, ValueBalance::zero())
        .unwrap();
    assert_eq!(fees, Some(amount(FEES)));

    // The coinbase adds the subsidy less the deposits, and the miner's fees, to the transparent
    // pool. Each transaction takes its fee from it.
    let [subsidy, deferred, miner_fees, fees, burned] =
        [subsidy, deferred, MINER_FEES, FEES, BURNED_FEES]
            .map(|value| i64::try_from(value).unwrap());
    let transparent = subsidy - deferred + miner_fees - fees;
    assert_eq!(transparent + deferred + burned, subsidy);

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
        [transparent, 0, 0, 0, 0, deferred, burned],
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

/// From NU8, blocks may include V7 transactions and V7 coinbase transactions that remove value
/// from circulation (ZIP 233), including removal-only transactions and coinbases with no
/// transparent outputs. Removed value reduces the issued supply (`pool_change.total()`) and
/// increases the NSM value balance (`pool_change.nsm_amount()`) by the exact total removed, while
/// keeping transaction fee accounting unchanged. Before NU8, a block carrying a V7 removal is
/// rejected.
#[tokio::test(flavor = "multi_thread")]
async fn nu8_zip233_nsm_removals_and_activation_boundary() {
    const TX_REMOVAL: u64 = 50_000;
    const REMOVAL_ONLY: u64 = SIGNED_VALUE - SIGNED_FEE;
    const COINBASE_REMOVAL: u64 = 25_000;
    const FEES: u64 = SIGNED_FEE * 2;
    const BURNED_FEES: u64 = FEES * 6 / 10;

    let _init_guard = zebra_test::init();
    let network = lockbox_network();
    let after_nu8 = (NU8_HEIGHT + 1).expect("height is valid");
    assert!(!nsm_reissuance_is_active(NU8_HEIGHT, &network));
    assert!(!nsm_reissuance_is_active(after_nu8, &network));

    let key = TransparentSigningKey::random();
    let address = key.address(network.kind());
    let spent_output = transparent::Output::new(SIGNED_VALUE.try_into().unwrap(), address.script());
    let utxos: Utxos = [
        (outpoint(10), utxo(spent_output.clone())),
        (outpoint(11), utxo(spent_output.clone())),
    ]
    .into();

    let tx_with_removal = Arc::new(
        Transaction::signed_transparent_v7_with_zip233(
            &network,
            NU8_HEIGHT,
            &key,
            &[(outpoint(10), spent_output.clone())],
            &[],
            amount(TX_REMOVAL),
        )
        .expect("signed V7 removal with change builds"),
    );
    let tx_removal_only = Arc::new(
        Transaction::signed_transparent_v7_with_zip233(
            &network,
            NU8_HEIGHT,
            &key,
            &[(outpoint(11), spent_output.clone())],
            &[],
            amount(REMOVAL_ONLY),
        )
        .expect("signed V7 removal-only transaction builds"),
    );
    assert!(tx_removal_only.outputs().is_empty());
    assert_eq!(stated_fee(&tx_with_removal), Some(SIGNED_FEE));
    assert_eq!(stated_fee(&tx_removal_only), Some(SIGNED_FEE));

    // Activation boundary: before NU8, a block carrying a V7 ZIP 233 removal is rejected.
    let before_nu8_block = block_at(
        &network,
        NU7_HEIGHT,
        SIGNED_FEE - SIGNED_FEE * 6 / 10,
        vec![tx_with_removal.clone()],
    );
    assert_eq!(
        verify(&network, &before_nu8_block, &utxos).await,
        Verdict::Block(BlockError::WrongTransactionConsensusBranchId),
    );

    // At NU8 and after NU8, blocks with both non-coinbase (including removal-only) and coinbase
    // ZIP 233 removals are accepted by semantic verification and subsidy checks.
    let removing_block_at = |height: Height| {
        let subsidy = u64::from(block_subsidy(height, &network).unwrap());
        let deferred = subsidy * 12 / 100;
        let mut cb_spec = Stated {
            height,
            subsidy,
            deposits: vec![(0, deferred)],
            fees: FEES,
        }
        .coinbase();
        let payout = u64::from(cb_spec.payout().unwrap());
        cb_spec.transparent_outputs = vec![(address, amount(payout - COINBASE_REMOVAL))];
        let coinbase = Arc::new(
            cb_spec
                .build_transparent_with_zip233(&network, amount(COINBASE_REMOVAL))
                .expect("V7 coinbase with ZIP 233 removal builds"),
        );
        block_with(
            &network,
            vec![coinbase, tx_with_removal.clone(), tx_removal_only.clone()],
        )
    };

    for height in [NU8_HEIGHT, after_nu8] {
        let block = removing_block_at(height);
        assert_eq!(subsidy_checks(&network, &block, FEES), Ok(()), "{height:?}");
        assert_eq!(
            verify(&network, &block, &utxos).await,
            Verdict::Accepted,
            "{height:?}"
        );
    }

    // A V7 coinbase that removes its entire payout with no transparent outputs is also accepted.
    let subsidy = u64::from(block_subsidy(NU8_HEIGHT, &network).unwrap());
    let deferred = subsidy * 12 / 100;
    let cb_full_spec = Stated {
        height: NU8_HEIGHT,
        subsidy,
        deposits: vec![(0, deferred)],
        fees: 0,
    }
    .coinbase();
    let full_payout = cb_full_spec.payout().unwrap();
    let cb_full_removal = Arc::new(
        cb_full_spec
            .build_transparent_with_zip233(&network, full_payout)
            .expect("removal-only V7 coinbase builds"),
    );
    assert!(cb_full_removal.outputs().is_empty());
    let full_removal_block = block_with(&network, vec![cb_full_removal]);
    assert_eq!(subsidy_checks(&network, &full_removal_block, 0), Ok(()));
    assert_eq!(
        verify(&network, &full_removal_block, &Utxos::new()).await,
        Verdict::Accepted,
    );

    // Compare issued supply and NSM value balance against a plain block with the same fees and
    // no ZIP 233 removals.
    let plain_tx_1 = Arc::new(
        Transaction::signed_transparent_v7(
            &network,
            NU8_HEIGHT,
            &key,
            &[(outpoint(10), spent_output.clone())],
            &[],
        )
        .unwrap(),
    );
    let plain_tx_2 = Arc::new(
        Transaction::signed_transparent_v7(
            &network,
            NU8_HEIGHT,
            &key,
            &[(outpoint(11), spent_output)],
            &[],
        )
        .unwrap(),
    );
    let plain_cb = Stated {
        height: NU8_HEIGHT,
        subsidy,
        deposits: vec![(0, deferred)],
        fees: FEES,
    }
    .built(&network);
    let plain_block = block_with(&network, vec![plain_cb, plain_tx_1, plain_tx_2]);
    assert_eq!(
        verify(&network, &plain_block, &utxos).await,
        Verdict::Accepted
    );

    let lockbox_change = DeferredPoolBalanceChange::new(amount(deferred).constrain().unwrap());
    let (plain_change, plain_fees) = plain_block
        .chain_value_pool_change_and_fees(&utxos, lockbox_change, &network, ValueBalance::zero())
        .unwrap();
    let removing_block = removing_block_at(NU8_HEIGHT);
    let (removing_change, removing_fees) = removing_block
        .chain_value_pool_change_and_fees(&utxos, lockbox_change, &network, ValueBalance::zero())
        .unwrap();

    assert_eq!(plain_fees, Some(amount(FEES)));
    assert_eq!(removing_fees, Some(amount(FEES)));

    let total_removed = i64::try_from(TX_REMOVAL + REMOVAL_ONLY + COINBASE_REMOVAL).unwrap();
    assert_eq!(
        removing_change.total().unwrap().zatoshis(),
        plain_change.total().unwrap().zatoshis() - total_removed,
    );
    assert_eq!(
        removing_change.nsm_amount().zatoshis(),
        plain_change.nsm_amount().zatoshis() + total_removed,
    );
    assert_eq!(
        removing_change.nsm_amount().zatoshis(),
        i64::try_from(BURNED_FEES).unwrap() + total_removed,
    );
    assert_eq!(
        removing_change.total().unwrap().zatoshis() + removing_change.nsm_amount().zatoshis(),
        i64::try_from(subsidy).unwrap(),
    );
}
