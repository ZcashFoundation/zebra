//! Tests for blocks whose coinbase transaction is a V7 transaction ([ZIP 248]).
//!
//! A V7 coinbase transaction has no transparent input. It states its block height in its
//! coinbase bundle.
//!
//! [ZIP 248]: https://zips.z.cash/zip-0248

use std::sync::Arc;

use zcash_primitives::transaction::{
    zip248::{BundleId, BundleType, BundleVariant, CoinbaseBundle, ValuePoolDeltas},
    Authorized, TransactionData, TxVersion, V7ConsensusError,
};
use zcash_protocol::{consensus::BranchId, value::Zatoshis};
use zcash_script::script;
use zcash_transparent::{
    address::Script,
    bundle::{self, OutPoint, TxIn, TxOut},
};

use crate::{
    amount::{Amount, DeferredPoolBalanceChange, NonNegative},
    block::{genesis::regtest_genesis_block, Block, Commitment, Height},
    history_tree::NonEmptyHistoryTree,
    parameters::{
        subsidy::{
            block_subsidy, funding_stream_address, miner_fees_are_valid, subsidy_is_valid,
            CoinbaseTransactionError, FundingStreamReceiver, SubsidyError,
        },
        test_networks,
        testnet::{
            ConfiguredActivationHeights, ConfiguredFundingStreamRecipient,
            ConfiguredFundingStreams, RegtestParameters,
        },
        Network, NetworkUpgrade,
    },
    primitives::zcash_history::BlockCommitmentTreeRoots,
    serialization::{SerializationError, ZcashDeserialize, ZcashDeserializeInto, ZcashSerialize},
    transaction::{
        self, LockTime, Transaction, TransparentSigningKey, V7Coinbase, MIN_TRANSPARENT_TX_SIZE,
        MIN_TX_SIZE,
    },
    transparent,
};

/// The NU8 activation height of [`network`].
const NU8_HEIGHT: Height = Height(10);

/// Returns a Regtest network with NU7 active from height 5 and NU8 from [`NU8_HEIGHT`].
fn network() -> Network {
    test_networks::with_activations(ConfiguredActivationHeights {
        nu7: Some(5),
        nu8: Some(NU8_HEIGHT.0),
        ..Default::default()
    })
}

fn amount(zatoshis: u64) -> Amount<NonNegative> {
    Amount::try_from(zatoshis).expect("valid amount")
}

/// Returns a V7 coinbase transaction that `zcash_primitives` builds for a block at `height`. It
/// states a subsidy of 1,000 zatoshis and pays it to two transparent outputs.
fn v7_coinbase(network: &Network, height: Height) -> Arc<Transaction> {
    let address = || TransparentSigningKey::random().address(network.kind());
    let coinbase = V7Coinbase {
        height,
        block_subsidy: amount(1_000),
        transparent_outputs: vec![(address(), amount(600)), (address(), amount(400))],
        ..Default::default()
    };

    Arc::new(Transaction::v7_coinbase(network, &coinbase).expect("the coinbase is valid"))
}

/// Returns a V7 transaction whose only input has a null prevout and a script that states height
/// 1, like the input of a coinbase transaction before V7. With `coinbase_height`, it also has a
/// coinbase bundle that states that height.
///
/// `zcash_primitives` does not build these transactions, so they are made from their parts,
/// serialized by that library, and parsed by Zebra.
fn v7_with_null_input(coinbase_height: Option<u32>) -> Arc<Transaction> {
    let height_one = Script(script::Code(vec![0x51, 0x00]));
    let coinbase = coinbase_height.map(|height| {
        CoinbaseBundle::from_parts(height.into(), Zatoshis::ZERO, Vec::new(), Vec::new(), None)
            .expect("the coinbase bundle is valid")
    });

    let data = TransactionData::<Authorized>::from_parts_with_value_pool_deltas(
        TxVersion::V7,
        BranchId::Nu8,
        0,
        0.into(),
        ValuePoolDeltas::empty(),
        Some(bundle::Bundle::from_legacy_parts(
            vec![TxIn::from_parts(OutPoint::NULL, height_one, u32::MAX)],
            vec![TxOut::new(Zatoshis::ZERO, Script::default())],
            bundle::Authorized,
        )),
        None,
        None,
        None,
        None,
        coinbase,
        Default::default(),
    )
    .expect("the transaction has no retained bundles");

    let mut bytes = Vec::new();
    data.freeze()
        .expect("the transaction has a valid format")
        .write(&mut bytes)
        .expect("writing to a vector does not fail");

    bytes
        .zcash_deserialize_into()
        .expect("Zebra reads a transaction that zcash_primitives wrote")
}

/// Returns a V5 transaction that spends a previous output.
fn v5_spend() -> Arc<Transaction> {
    Arc::new(Transaction::test_v5(
        NetworkUpgrade::Nu8,
        vec![transparent::Input::PrevOut {
            outpoint: transparent::OutPoint::from_usize(transaction::Hash([1; 32]), 0),
            unlock_script: transparent::Script::new(&[]),
            sequence: u32::MAX,
        }],
        vec![transparent::Output::new(
            amount(1),
            transparent::Script::new(&[0x51]),
        )],
        LockTime::unlocked(),
        Height(0),
    ))
}

/// Returns a V5 coinbase transaction for a block at `height`.
fn v5_coinbase(height: Height) -> Arc<Transaction> {
    Arc::new(Transaction::test_v5(
        NetworkUpgrade::Nu8,
        vec![transparent::Input::Coinbase {
            height,
            data: vec![0],
            sequence: u32::MAX,
        }],
        vec![transparent::Output::new(
            amount(1),
            transparent::Script::new(&[0x51]),
        )],
        LockTime::unlocked(),
        height,
    ))
}

/// Returns a block with `transactions` and the header of the Regtest genesis block, apart from
/// its Merkle root.
fn block_with(transactions: Vec<Arc<Transaction>>) -> Arc<Block> {
    let mut header = *regtest_genesis_block().header;
    header.merkle_root = transactions.iter().map(|tx| tx.hash()).collect();

    Arc::new(Block {
        header: Arc::new(header),
        transactions,
    })
}

/// A coinbase transaction before V7 states its height in its input, and a V7 one in its
/// coinbase bundle and nowhere else. A block has the height of its first transaction.
#[test]
fn coinbase_height_of_each_transaction_version() {
    let _init_guard = zebra_test::init();
    let network = network();

    let vector = |bytes: &[u8]| {
        let block: Block = bytes.zcash_deserialize_into().expect("the block is valid");
        block.transactions[0].clone()
    };
    let key = TransparentSigningKey::random();
    let v7_spend = Transaction::signed_transparent_v7(
        &network,
        NU8_HEIGHT,
        &key,
        &[(
            transparent::OutPoint::from_usize(transaction::Hash([1; 32]), 0),
            transparent::Output::new(amount(1_000_000), key.address(network.kind()).script()),
        )],
        &[],
    )
    .expect("the spend is funded");
    let smallest = |height| {
        Arc::new(
            Transaction::smallest_v7_coinbase(&network, Height(height))
                .expect("the coinbase is valid"),
        )
    };

    for (name, transaction, version, is_coinbase, expected) in [
        (
            "a V1 coinbase",
            vector(&zebra_test::vectors::BLOCK_MAINNET_1_BYTES),
            1,
            true,
            Some(Height(1)),
        ),
        (
            "a V5 coinbase",
            vector(&zebra_test::vectors::BLOCK_MAINNET_1687107_BYTES),
            5,
            true,
            Some(Height(1_687_107)),
        ),
        ("a V5 spend", v5_spend(), 5, false, None),
        (
            "a V7 coinbase",
            v7_coinbase(&network, NU8_HEIGHT),
            7,
            true,
            Some(NU8_HEIGHT),
        ),
        (
            "a V7 coinbase at the largest height that Zebra supports",
            smallest(Height::MAX.0),
            7,
            true,
            Some(Height::MAX),
        ),
        (
            "a V7 coinbase above the largest height that Zebra supports",
            smallest(Height::MAX.0 + 1),
            7,
            true,
            None,
        ),
        (
            "a V7 coinbase at the largest height that it can state",
            smallest(u32::MAX),
            7,
            true,
            None,
        ),
        (
            // Its input states height 1.
            "a V7 coinbase bundle and a null prevout input",
            v7_with_null_input(Some(NU8_HEIGHT.0)),
            7,
            true,
            Some(NU8_HEIGHT),
        ),
        (
            "a V7 transaction with a null prevout input and no coinbase bundle",
            v7_with_null_input(None),
            7,
            false,
            None,
        ),
        ("a V7 spend", Arc::new(v7_spend), 7, false, None),
    ] {
        assert_eq!(transaction.version(), version, "{name}");
        assert_eq!(transaction.is_coinbase(), is_coinbase, "{name}");
        assert_eq!(transaction.coinbase_height(), expected, "{name}");

        assert_eq!(
            block_with(vec![transaction.clone()]).coinbase_height(),
            expected,
            "{name}, as the first transaction of a block"
        );
        assert_eq!(
            block_with(vec![v5_spend(), transaction]).coinbase_height(),
            None,
            "{name}, as the second transaction of a block"
        );
    }
}

/// The transparent outputs of a block's first transaction are coinbase outputs, created at the
/// height that a V7 coinbase transaction states. The outputs of a later transaction are not,
/// even if it has a coinbase bundle: a block rule has to reject that transaction.
#[test]
fn v7_coinbase_outputs_are_coinbase_utxos_at_the_stated_height() {
    let _init_guard = zebra_test::init();
    let network = network();
    let coinbase = v7_coinbase(&network, NU8_HEIGHT);
    assert_eq!(coinbase.outputs().len(), 2);

    for (name, transactions, coinbase_index) in [
        (
            "the V7 coinbase is the first transaction",
            vec![coinbase.clone(), v5_spend()],
            0,
        ),
        (
            "the V7 coinbase follows a V5 coinbase",
            vec![v5_coinbase(NU8_HEIGHT), coinbase.clone()],
            1,
        ),
    ] {
        let block = block_with(transactions);
        let hashes: Vec<_> = block.transactions.iter().map(|tx| tx.hash()).collect();
        let utxos = transparent::new_ordered_outputs(&block, &hashes);

        // Each block has three outputs: one of its V5 transaction, and two of the V7 coinbase.
        assert_eq!(utxos.len(), 3, "{name}");
        let mut v7_coinbase_outputs = 0;
        for (outpoint, utxo) in utxos {
            let index = hashes
                .iter()
                .position(|hash| *hash == outpoint.hash)
                .expect("the output is in the block");

            assert_eq!(utxo.tx_index_in_block, index, "{name}");
            assert_eq!(utxo.utxo.height, NU8_HEIGHT, "{name}");
            assert_eq!(utxo.utxo.from_coinbase, index == 0, "{name}");
            if index == coinbase_index {
                v7_coinbase_outputs += 1;
            }
        }
        assert_eq!(v7_coinbase_outputs, 2, "{name}");
    }
}

/// The block commitment and the history tree of a block depend on its height. They work for a
/// block whose height is in a V7 coinbase transaction.
#[test]
fn v7_coinbase_block_has_a_commitment_and_a_history_tree_leaf() {
    let _init_guard = zebra_test::init();
    let network = network();
    let next_height = Height(NU8_HEIGHT.0 + 1);
    let (sapling, orchard, ironwood) = Default::default();
    let roots = || BlockCommitmentTreeRoots {
        sapling: &sapling,
        orchard: &orchard,
        ironwood: &ironwood,
    };

    let first = block_with(vec![v7_coinbase(&network, NU8_HEIGHT)]);
    let second = block_with(vec![v7_coinbase(&network, next_height)]);

    for block in [&first, &second] {
        assert!(matches!(
            block.commitment(&network),
            Ok(Commitment::ChainHistoryBlockTxAuthCommitment(_))
        ));
        block
            .check_transaction_network_upgrade_consistency(&network)
            .expect("a V7 coinbase has the branch ID of its block");
    }

    // The first block starts the tree of NU8, and the second one adds a leaf to it.
    let mut tree = NonEmptyHistoryTree::from_block(&network, first, roots())
        .expect("the activation block starts a tree");
    assert_eq!(tree.current_height(), NU8_HEIGHT);
    assert_eq!(tree.size(), 1);

    tree.push(second, roots())
        .expect("the next block extends the tree");
    assert_eq!(tree.current_height(), next_height);
    assert_eq!(tree.size(), 3);
}

/// Returns a Regtest network with NU8 active from [`NU8_HEIGHT`], and funding streams that pay
/// 12% of the block subsidy into the deferred pool from that height. Its NU6.1 activation block,
/// which is at `nu6_1_height`, pays `lockbox_disbursement` out of the deferred pool, if there is
/// one.
fn lockbox_network(
    nu6_1_height: u32,
    lockbox_disbursement: Option<(transparent::Address, Amount<NonNegative>)>,
) -> Network {
    let recipients = [(FundingStreamReceiver::Deferred, 12)].map(|(receiver, numerator)| {
        ConfiguredFundingStreamRecipient {
            numerator,
            ..ConfiguredFundingStreamRecipient::new_for(receiver)
        }
    });

    Network::new_regtest(RegtestParameters {
        activation_heights: ConfiguredActivationHeights {
            nu6_1: Some(nu6_1_height),
            nu8: Some(NU8_HEIGHT.0),
            ..Default::default()
        },
        funding_streams: Some(vec![ConfiguredFundingStreams {
            height_range: Some(NU8_HEIGHT..Height(NU8_HEIGHT.0 + 10)),
            recipients: Some(recipients.to_vec()),
        }]),
        lockbox_disbursements: Some(lockbox_disbursement.into_iter().map(Into::into).collect()),
        ..Default::default()
    })
}

/// Returns the result of the two subsidy checks for `block`, whose subsidy is `subsidy` and
/// whose transactions pay `fees`.
fn subsidy_checks(
    network: &Network,
    block: &Block,
    subsidy: Amount<NonNegative>,
    fees: u64,
) -> Result<DeferredPoolBalanceChange, SubsidyError> {
    let result = subsidy_is_valid(block, network, subsidy).and_then(|lockbox_change| {
        miner_fees_are_valid(
            &block.transactions[0],
            NU8_HEIGHT,
            amount(fees),
            subsidy,
            lockbox_change,
            network,
        )?;

        Ok(lockbox_change)
    });

    match result {
        Ok(lockbox_change) => Ok(lockbox_change),
        Err(CoinbaseTransactionError::Subsidy(error)) => Err(error),
        Err(error) => panic!("unexpected coinbase error: {error:?}"),
    }
}

/// The subsidy checks compare the subsidy, the lockbox deposits and the fees that a V7 coinbase
/// transaction states with the block's. A coinbase that states a wrong value is rejected with
/// the error of that value, also when its outputs are the ones of a valid coinbase, and where
/// the block has no subsidy.
///
/// At a height with a lockbox disbursement, the deposit into the deferred pool is the whole
/// value of its funding stream. The balance check counts the stream less the disbursement, as
/// it does for a coinbase of an earlier version, so no V7 coinbase is valid at that height.
#[test]
fn subsidy_checks_compare_the_values_that_a_v7_coinbase_states() {
    use SubsidyError::{
        CoinbaseFeesMismatch, CoinbaseLockboxDepositsMismatch, CoinbaseSubsidyMismatch,
        InvalidMinerFees,
    };

    let _init_guard = zebra_test::init();

    // The NU6.1 activation block is before NU8 on the first network, and has no disbursement.
    let network = lockbox_network(5, None);
    let subsidy = u64::from(block_subsidy(NU8_HEIGHT, &network).expect("the height is valid"));
    let deferred = subsidy * 12 / 100;
    assert!(deferred > 0);
    let address = TransparentSigningKey::random().address(network.kind());

    // On the second network, the NU6.1 activation block is the NU8 one, and pays a disbursement.
    let disbursed = 1_000;
    let disbursement_network = lockbox_network(NU8_HEIGHT.0, Some((address, amount(disbursed))));
    assert_eq!(
        NetworkUpgrade::Nu6_1.activation_height(&disbursement_network),
        Some(NU8_HEIGHT)
    );
    assert_eq!(
        block_subsidy(NU8_HEIGHT, &disbursement_network),
        Ok(amount(subsidy))
    );

    // A coinbase that states a subsidy, deposits and fees, and pays `extra_output` and then
    // the rest of what the stated values leave.
    let block = |subsidy: u64, deposits: &[(u64, u64)], fees: u64, extra_output: u64| {
        let mut coinbase = V7Coinbase {
            height: NU8_HEIGHT,
            block_subsidy: amount(subsidy),
            lockbox_deposits: deposits
                .iter()
                .map(|&(id, value)| (id, amount(value)))
                .collect(),
            transaction_fees: amount(fees),
            ..Default::default()
        };
        let payout = coinbase.payout().expect("the stated values leave a payout");
        let rest = (payout - amount(extra_output)).expect("the payout covers the output");
        coinbase.transparent_outputs = vec![(address, amount(extra_output)), (address, rest)];

        let coinbase = Transaction::v7_coinbase(&network, &coinbase)
            .expect("zcash_primitives builds the test coinbase");
        block_with(vec![Arc::new(coinbase)])
    };
    let deposits = [(0, deferred)];
    // The deferred pool gets its funding stream less the disbursement.
    let lockbox_change = |deferred: u64, disbursed: u64| {
        let deferred = i64::try_from(deferred).expect("the test values fit")
            - i64::try_from(disbursed).expect("the test values fit");
        DeferredPoolBalanceChange::new(Amount::try_from(deferred).expect("valid amount"))
    };

    // The name of the case, the network, the block, the subsidy and the fees of the block, and
    // the result of the checks.
    let cases = [
        (
            "the block's values",
            &network,
            block(subsidy, &deposits, 5, 1),
            subsidy,
            5,
            Ok(lockbox_change(deferred, 0)),
        ),
        (
            "a subsidy and a deposit that are one zatoshi more",
            &network,
            block(subsidy + 1, &[(0, deferred + 1)], 5, 1),
            subsidy,
            5,
            Err(CoinbaseSubsidyMismatch),
        ),
        (
            "a deposit into the second lockbox, which has no funding stream",
            &network,
            block(subsidy, &[(1, deferred)], 5, 1),
            subsidy,
            5,
            Err(CoinbaseLockboxDepositsMismatch),
        ),
        (
            "no deposit, in a block whose funding stream pays the lockbox",
            &network,
            block(subsidy, &[], 5, 1),
            subsidy,
            5,
            Err(CoinbaseLockboxDepositsMismatch),
        ),
        (
            // Fees of 4 and of 5 zatoshis both leave the miner 2.
            "fees that are one zatoshi less",
            &network,
            block(subsidy, &deposits, 4, 1),
            subsidy,
            5,
            Err(CoinbaseFeesMismatch),
        ),
        (
            "no fees, in a block with fees",
            &network,
            block(subsidy, &deposits, 0, 1),
            subsidy,
            5,
            Err(CoinbaseFeesMismatch),
        ),
        // A funding stream that rounds to zero has no deposit.
        (
            "no deposit, in a block whose subsidy leaves the lockbox nothing",
            &network,
            block(5, &[], 5, 1),
            5,
            5,
            Ok(lockbox_change(0, 0)),
        ),
        // A block without a subsidy has no funding streams.
        (
            "no subsidy, in a block without a subsidy",
            &network,
            block(0, &[], 5, 1),
            0,
            5,
            Ok(DeferredPoolBalanceChange::zero()),
        ),
        (
            "a subsidy, in a block without a subsidy",
            &network,
            block(1, &[], 5, 1),
            0,
            5,
            Err(CoinbaseSubsidyMismatch),
        ),
        // The NU6.1 activation block pays the disbursement to its address.
        (
            "the whole funding stream as the deposit, at a disbursement height",
            &disbursement_network,
            block(subsidy, &deposits, 5, disbursed),
            subsidy,
            5,
            Err(InvalidMinerFees),
        ),
        (
            "the funding stream less the disbursement as the deposit",
            &disbursement_network,
            block(subsidy, &[(0, deferred - disbursed)], 5, disbursed),
            subsidy,
            5,
            Err(CoinbaseLockboxDepositsMismatch),
        ),
    ];
    for (name, network, block, subsidy, fees, expected) in cases {
        assert_eq!(
            subsidy_checks(network, &block, amount(subsidy), fees),
            expected,
            "{name}"
        );
    }

    // A coinbase of an earlier version states no value. It is valid at the disbursement height
    // when it pays the disbursement and the miner.
    let miner = subsidy - deferred + 2;
    let v5_coinbase = Transaction::test_v5(
        NetworkUpgrade::Nu8,
        vec![transparent::Input::Coinbase {
            height: NU8_HEIGHT,
            data: vec![0],
            sequence: u32::MAX,
        }],
        vec![
            transparent::Output::new(amount(disbursed), address.script()),
            transparent::Output::new(amount(miner), address.script()),
        ],
        LockTime::unlocked(),
        NU8_HEIGHT,
    );
    assert_eq!(
        subsidy_checks(
            &disbursement_network,
            &block_with(vec![Arc::new(v5_coinbase)]),
            amount(subsidy),
            5
        ),
        Ok(lockbox_change(deferred, disbursed)),
    );
}

/// A V7 coinbase transaction pays a funding stream that has an address with an output, like a
/// coinbase transaction of an earlier version, and states no deposit for it.
#[test]
fn v7_coinbase_pays_a_funding_stream_to_an_address_with_an_output() {
    let _init_guard = zebra_test::init();

    // Funding streams that pay 8% of the block subsidy to an address, and 12% of it into the
    // deferred pool.
    let grants = ConfiguredFundingStreamRecipient::new_for(FundingStreamReceiver::MajorGrants);
    let deferred = ConfiguredFundingStreamRecipient {
        numerator: 12,
        ..ConfiguredFundingStreamRecipient::new_for(FundingStreamReceiver::Deferred)
    };
    assert_eq!(grants.numerator, 8);
    let network = Network::new_regtest(RegtestParameters {
        activation_heights: ConfiguredActivationHeights {
            nu8: Some(NU8_HEIGHT.0),
            ..Default::default()
        },
        funding_streams: Some(vec![ConfiguredFundingStreams {
            height_range: Some(NU8_HEIGHT..Height(NU8_HEIGHT.0 + 10)),
            recipients: Some(vec![grants, deferred]),
        }]),
        ..Default::default()
    });
    let subsidy = u64::from(block_subsidy(NU8_HEIGHT, &network).expect("the height is valid"));
    let (grant, deferred) = (subsidy * 8 / 100, subsidy * 12 / 100);
    let grant_address =
        *funding_stream_address(NU8_HEIGHT, &network, FundingStreamReceiver::MajorGrants)
            .expect("the funding stream has an address");
    let miner_address = TransparentSigningKey::random().address(network.kind());

    // The coinbase states the deposit into the deferred pool, and pays `grant` to
    // `grant_address` and the rest of what the stated values leave to the miner.
    let block = |grant_address: transparent::Address| {
        let mut coinbase = V7Coinbase {
            height: NU8_HEIGHT,
            block_subsidy: amount(subsidy),
            lockbox_deposits: vec![(0, amount(deferred))],
            ..Default::default()
        };
        let payout = coinbase.payout().expect("the stated values leave a payout");
        let rest = (payout - amount(grant)).expect("the payout covers the grant");
        coinbase.transparent_outputs = vec![(grant_address, amount(grant)), (miner_address, rest)];

        let coinbase = Transaction::v7_coinbase(&network, &coinbase)
            .expect("zcash_primitives builds the test coinbase");
        block_with(vec![Arc::new(coinbase)])
    };

    assert_eq!(
        subsidy_checks(&network, &block(grant_address), amount(subsidy), 0),
        Ok(DeferredPoolBalanceChange::new(
            amount(deferred).constrain().expect("valid amount")
        )),
    );
    assert_eq!(
        subsidy_checks(&network, &block(miner_address), amount(subsidy), 0),
        Err(SubsidyError::FundingStreamNotFound),
    );
}

/// The smallest V7 coinbase transaction that follows the V7 rules is [`MIN_TX_SIZE`] bytes,
/// which is less than the smallest transaction of an earlier version. A block that only has
/// that transaction parses.
///
/// A coinbase transaction with no output and no ZIP 233 removal breaks the rules. It parses
/// alone, but a block that only has it is too small to parse. With a nonzero ZIP 233 removal,
/// the removal satisfies the output-side condition and the transaction is larger than `MIN_TX_SIZE`.
#[test]
fn block_with_the_smallest_v7_coinbase_parses() {
    let _init_guard = zebra_test::init();
    let network = network();

    let coinbase = Transaction::smallest_v7_coinbase(&network, NU8_HEIGHT)
        .expect("the smallest coinbase is valid");
    coinbase
        .check_v7_consensus_rules()
        .expect("the smallest coinbase follows the V7 rules");
    assert!(coinbase.is_coinbase());

    let size = coinbase
        .zcash_serialize_to_vec()
        .expect("the coinbase serializes")
        .len() as u64;
    assert_eq!(size, 53);
    assert_eq!(size, MIN_TX_SIZE);
    assert!(size < MIN_TRANSPARENT_TX_SIZE);

    let block = block_with(vec![Arc::new(coinbase)]);
    let bytes = block
        .zcash_serialize_to_vec()
        .expect("the block serializes");
    let parsed = Block::zcash_deserialize(&bytes[..]).expect("the block parses");
    assert_eq!(parsed.coinbase_height(), Some(NU8_HEIGHT));
    assert_eq!(parsed, *block);

    // The V7 rules count an amount that ZIP 233 removes from circulation in place of an output.
    // Such a transaction is larger: its two value pool deltas take 20 bytes, where the output of
    // the smallest coinbase takes 16.
    let with_zip233_amount = v7_coinbase_without_output(1);
    assert_eq!(with_zip233_amount.check_v7_consensus_rules(), Ok(()));
    let mut bytes = Vec::new();
    with_zip233_amount
        .freeze()
        .expect("the transaction has a valid format")
        .write(&mut bytes)
        .expect("writing to a vector does not fail");
    assert_eq!(bytes.len() as u64, MIN_TX_SIZE + 4);

    // With no amount, the transaction still parses, but it is too small for a block. It is not
    // a valid coinbase: a coinbase needs an output.
    let mut too_small = Vec::new();
    block
        .header
        .zcash_serialize(&mut too_small)
        .expect("the header serializes");
    too_small.push(1);
    let without_output = v7_coinbase_without_output(0);
    assert_eq!(
        without_output.check_v7_consensus_rules(),
        Err(V7ConsensusError::MissingOutputSideCondition)
    );
    let mut bytes = Vec::new();
    without_output
        .freeze()
        .expect("the transaction has a valid format")
        .write(&mut bytes)
        .expect("writing to a vector does not fail");
    assert_eq!(bytes.len() as u64, MIN_TX_SIZE - 16);
    Transaction::zcash_deserialize(&bytes[..]).expect("the transaction parses alone");
    too_small.extend(bytes);
    assert!(matches!(
        Block::zcash_deserialize(&too_small[..]),
        Err(SerializationError::Parse(
            "block transactions are smaller than the smallest valid transaction"
        ))
    ));
}

/// Returns a V7 coinbase transaction for [`NU8_HEIGHT`] that has no output. Its subsidy is
/// `zip233_amount`, and it removes all of it from circulation ([ZIP 233]).
///
/// With an amount of zero, it has a coinbase bundle and nothing else.
///
/// [ZIP 233]: https://zips.z.cash/zip-0233
fn v7_coinbase_without_output(zip233_amount: u64) -> TransactionData<Authorized> {
    let subsidy = Zatoshis::from_u64(zip233_amount).expect("the amount is valid");
    let coinbase =
        CoinbaseBundle::from_parts(NU8_HEIGHT.0.into(), subsidy, Vec::new(), Vec::new(), None)
            .expect("the coinbase bundle is valid");
    // A value pool delta of zero has no entry.
    let deltas = ValuePoolDeltas::from_entries([
        (
            BundleId::new(BundleType::COINBASE, BundleVariant::DEFAULT),
            subsidy.into(),
        ),
        (
            BundleId::new(BundleType::ZIP233_NSM, BundleVariant::DEFAULT),
            -subsidy,
        ),
    ])
    .expect("the bundle types are different");

    TransactionData::<Authorized>::from_parts_with_value_pool_deltas(
        TxVersion::V7,
        BranchId::Nu8,
        0,
        NU8_HEIGHT.0.into(),
        deltas,
        None,
        None,
        None,
        None,
        None,
        Some(coinbase),
        Default::default(),
    )
    .expect("the transaction has no retained bundles")
}

/// ZIP 233 counts the value a V7 coinbase transaction removes from circulation as part of its
/// total output value, so a coinbase that pays out less by that amount (or removes its entire
/// payout with no transparent outputs) still claims the whole subsidy and fees.
#[test]
fn v7_coinbase_may_remove_value_from_circulation() {
    let _init_guard = zebra_test::init();
    let network = lockbox_network(5, None);
    let subsidy = block_subsidy(NU8_HEIGHT, &network).expect("the height is valid");
    let subsidy_u64 = u64::from(subsidy);
    let deferred = subsidy_u64 * 12 / 100;
    let fees: u64 = 10_000;
    let address = TransparentSigningKey::random().address(network.kind());

    let mut coinbase_spec = V7Coinbase {
        height: NU8_HEIGHT,
        block_subsidy: subsidy,
        lockbox_deposits: vec![(0, amount(deferred))],
        transaction_fees: amount(fees),
        ..Default::default()
    };
    let payout = u64::from(coinbase_spec.payout().expect("payout is valid"));

    // Partial removal: outputs pay `payout - removed`, and ZIP 233 removes `removed`.
    let removed: u64 = 1_000;
    coinbase_spec.transparent_outputs = vec![(address, amount(payout - removed))];
    let partial = coinbase_spec
        .build_transparent_with_zip233(&network, amount(removed))
        .expect("partial removal coinbase builds");
    assert_eq!(partial.check_v7_consensus_rules(), Ok(()));
    assert_eq!(partial.zip233_amount(), amount(removed));
    assert_eq!(
        partial.nsm_value_balance().nsm_amount().zatoshis(),
        -(removed as i64)
    );
    assert!(subsidy_checks(
        &network,
        &block_with(vec![Arc::new(partial)]),
        subsidy,
        fees
    )
    .is_ok());

    // Full removal: no transparent outputs at all; ZIP 233 removes the entire payout.
    coinbase_spec.transparent_outputs = Vec::new();
    let full = coinbase_spec
        .build_transparent_with_zip233(&network, amount(payout))
        .expect("full removal coinbase builds");
    assert_eq!(full.check_v7_consensus_rules(), Ok(()));
    assert!(full.outputs().is_empty());
    assert_eq!(full.zip233_amount(), amount(payout));
    assert!(subsidy_checks(&network, &block_with(vec![Arc::new(full)]), subsidy, fees).is_ok());

    // Mismatched removal: if the coinbase removes 1 zatoshi less without paying it out (even if
    // its deltas sum to zero via a skewed coinbase delta), `miner_fees_are_valid` rejects it.
    let deltas = ValuePoolDeltas::from_entries([
        (
            BundleId::new(BundleType::TRANSPARENT, BundleVariant::DEFAULT),
            zcash_protocol::value::ZatBalance::from_i64(-((payout - removed) as i64)).unwrap(),
        ),
        (
            BundleId::new(BundleType::COINBASE, BundleVariant::DEFAULT),
            zcash_protocol::value::ZatBalance::from_i64(
                (subsidy_u64 - deferred - fees * 6 / 10 - 1) as i64,
            )
            .unwrap(),
        ),
        (
            BundleId::new(BundleType::FEE, BundleVariant::DEFAULT),
            zcash_protocol::value::ZatBalance::from_i64(fees as i64).unwrap(),
        ),
        (
            BundleId::new(BundleType::ZIP233_NSM, BundleVariant::DEFAULT),
            zcash_protocol::value::ZatBalance::from_i64(-((removed - 1) as i64)).unwrap(),
        ),
    ])
    .unwrap();
    let cb_bundle = CoinbaseBundle::from_parts(
        NU8_HEIGHT.0.into(),
        Zatoshis::from_u64(subsidy_u64).unwrap(),
        vec![(
            zcash_primitives::transaction::zip248::LockboxId::new(0).unwrap(),
            Zatoshis::from_u64(deferred).unwrap(),
        )],
        Vec::new(),
        None,
    )
    .unwrap();
    let t_bundle = zcash_transparent::bundle::Bundle::from_parts(
        Vec::new(),
        vec![zcash_transparent::bundle::TxOut::new(
            Zatoshis::from_u64(payout - removed).unwrap(),
            zcash_transparent::address::TransparentAddress::try_from(address)
                .unwrap()
                .script()
                .into(),
        )],
        Vec::new(),
        Vec::new(),
        zcash_transparent::bundle::Authorized,
    );
    let bad_data = TransactionData::<Authorized>::from_parts_with_value_pool_deltas(
        TxVersion::V7,
        BranchId::Nu8,
        0,
        NU8_HEIGHT.0.into(),
        deltas,
        Some(t_bundle),
        None,
        None,
        None,
        None,
        Some(cb_bundle),
        Default::default(),
    )
    .unwrap();
    let bad_tx = Transaction(bad_data.freeze().unwrap());
    assert_eq!(
        subsidy_checks(&network, &block_with(vec![Arc::new(bad_tx)]), subsidy, fees),
        Err(SubsidyError::InvalidMinerFees)
    );
}
