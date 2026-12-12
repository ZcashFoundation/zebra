//! Unit tests for [`Transaction::miner_fee`], [`Block::transaction_fees`], and
//! [`Block::chain_value_pool_change_and_fees`].

use std::{collections::HashMap, sync::Arc};

use zcash_primitives::transaction::{
    zip248::{BundleId, BundleType, BundleVariant, ValuePoolDeltas},
    Authorized, TransactionData, TxVersion,
};
use zcash_protocol::{consensus::BranchId, value::ZatBalance};

use crate::{
    amount::{Amount, DeferredPoolBalanceChange, NonNegative},
    block::{Block, Height},
    parameters::{
        subsidy::block_subsidy, test_networks, testnet::ConfiguredActivationHeights, Network,
        NetworkKind, NetworkUpgrade,
    },
    serialization::{ZcashDeserializeInto, ZcashSerialize},
    transaction::{self, LockTime, Transaction, TransparentSigningKey, V7Coinbase},
    transparent::{self, Input, OutPoint, Output, PqFormat, PqInput, PqLock, PqOutput, PqScheme},
    value_balance::{ValueBalance, ValueBalanceError},
};

fn amount(value: u64) -> Amount<NonNegative> {
    Amount::try_from(value).expect("test value fits in Amount<NonNegative>")
}

fn nu8_network() -> Network {
    test_networks::with_activations(ConfiguredActivationHeights {
        nu7: Some(1),
        nu8: Some(2),
        ..Default::default()
    })
}

fn legacy_outpoint(tag: u8) -> OutPoint {
    OutPoint {
        hash: transaction::Hash([tag; 32]),
        index: 0,
    }
}

fn pq_outpoint(tag: u8) -> OutPoint {
    OutPoint {
        hash: transaction::Hash([tag; 32]),
        index: 1,
    }
}

fn legacy_output(value: u64) -> Output {
    Output::new(
        amount(value),
        transparent::Address::from_pub_key_hash(NetworkKind::Regtest, [0x11; 20]).script(),
    )
}

fn pq_output(value: u64, tag: u8) -> PqOutput {
    PqOutput::new(
        amount(value),
        PqLock {
            format: PqFormat::ZERO,
            scheme: PqScheme::BONSAI,
            commitment: [tag; transparent::PQ_COMMITMENT_LEN],
        },
    )
}

fn build_v7_with_deltas(
    inputs: Vec<Input>,
    outputs: Vec<Output>,
    pq_inputs: Vec<PqInput>,
    pq_outputs: Vec<PqOutput>,
    deltas: &[(BundleType, i64)],
) -> Transaction {
    let base = Transaction::test_v7(
        inputs,
        outputs,
        pq_inputs,
        pq_outputs,
        LockTime::unlocked(),
        Height(10),
    );
    let base_data: &TransactionData<Authorized> = &base;
    let value_pool_deltas = ValuePoolDeltas::from_entries(deltas.iter().map(|&(ty, val)| {
        (
            BundleId::new(ty, BundleVariant::DEFAULT),
            ZatBalance::from_i64(val).expect("test delta in ZatBalance range"),
        )
    }))
    .expect("distinct bundle types");

    let data = TransactionData::from_parts_with_value_pool_deltas(
        TxVersion::V7,
        BranchId::Nu8,
        base_data.lock_time(),
        base_data.expiry_height(),
        value_pool_deltas,
        base_data.transparent_bundle().cloned(),
        None,
        None,
        None,
        None,
        None,
        Default::default(),
    )
    .expect("valid V7 transaction data");

    Transaction(data.freeze().expect("deltas sum to zero"))
}

/// V7 non-coinbase transactions return their explicit `FEE` entry directly without consulting
/// `utxos`, including when spending post-quantum inputs and removing value via ZIP 233.
#[test]
fn v7_miner_fee_uses_explicit_fee_entry_with_pq_and_zip233() {
    let _init_guard = zebra_test::init();
    let empty_utxos: HashMap<OutPoint, transparent::Utxo> = HashMap::new();

    let in_legacy = legacy_outpoint(1);
    let in_pq = pq_outpoint(2);

    // Spent: 70,000 legacy + 30,000 PQ = 100,000.
    // Created: 40,000 legacy + 35,000 PQ = 75,000.
    // Transparent delta = +25,000, split into 15,000 explicit fee and 10,000 ZIP 233 removal.
    let tx = build_v7_with_deltas(
        vec![Input::PrevOut {
            outpoint: in_legacy,
            unlock_script: transparent::Script::new(&[0x51]),
            sequence: u32::MAX,
        }],
        vec![legacy_output(40_000)],
        vec![PqInput {
            outpoint: in_pq,
            sequence: u32::MAX,
            unlock_script: transparent::Script::new(&[0x01, 0x51]),
        }],
        vec![pq_output(35_000, 0xaa)],
        &[
            (BundleType::TRANSPARENT, 25_000),
            (BundleType::FEE, -15_000),
            (BundleType::ZIP233_NSM, -10_000),
        ],
    );
    assert_eq!(tx.check_v7_consensus_rules(), Ok(()));

    // V7 reads the explicit fee entry directly without looking up `utxos`.
    assert_eq!(tx.miner_fee(&empty_utxos), Ok(Some(amount(15_000))));

    // Matches the UTXO-derived remaining transaction value when spent coins are supplied.
    let spent_utxos = HashMap::from([
        (
            in_legacy,
            transparent::Utxo::new(legacy_output(70_000), Height(1), false),
        ),
        (
            in_pq,
            transparent::Utxo::new_pq(pq_output(30_000, 0xbb), Height(1), false),
        ),
    ]);
    assert_eq!(
        tx.value_balance(&spent_utxos)
            .expect("valid balance")
            .remaining_transaction_value(),
        Ok(amount(15_000))
    );

    // A zero-fee V7 transaction omits `BundleType::FEE` and still reports `Some(0)`.
    let zero_fee_tx = build_v7_with_deltas(
        vec![Input::PrevOut {
            outpoint: in_legacy,
            unlock_script: transparent::Script::new(&[0x51]),
            sequence: u32::MAX,
        }],
        vec![legacy_output(60_000)],
        Vec::new(),
        Vec::new(),
        &[
            (BundleType::TRANSPARENT, 10_000),
            (BundleType::ZIP233_NSM, -10_000),
        ],
    );
    assert_eq!(zero_fee_tx.check_v7_consensus_rules(), Ok(()));
    assert_eq!(
        zero_fee_tx.miner_fee(&empty_utxos),
        Ok(Some(Amount::zero()))
    );

    // Block fee helpers use the same explicit fee entry on NU8 blocks.
    let network = nu8_network();
    let height = Height(2);
    let subsidy = block_subsidy(height, &network).expect("subsidy exists");
    let address = TransparentSigningKey::random().address(network.kind());
    let coinbase_spec = V7Coinbase {
        height,
        block_subsidy: subsidy,
        transaction_fees: amount(15_000),
        ..Default::default()
    };
    let payout = coinbase_spec.payout().expect("valid payout");
    let coinbase = Transaction::v7_coinbase(
        &network,
        &V7Coinbase {
            transparent_outputs: vec![(address, payout)],
            ..coinbase_spec
        },
    )
    .expect("V7 coinbase builds");

    let mut block: Block = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into()
        .expect("block vector deserializes");
    block.transactions = vec![Arc::new(coinbase), Arc::new(tx), Arc::new(zero_fee_tx)];

    // `Block::transaction_fees` reads V7 fees without needing `spent_utxos`.
    assert_eq!(block.transaction_fees(&empty_utxos), Ok(amount(15_000)));

    let coinbase_only_spent = HashMap::from([
        (
            in_legacy,
            transparent::Utxo::new(legacy_output(70_000), Height(1), false),
        ),
        (
            in_pq,
            transparent::Utxo::new_pq(pq_output(30_000, 0xbb), Height(1), false),
        ),
    ]);
    let mut single_tx_block = block.clone();
    single_tx_block.transactions.truncate(2);
    let (_pool_change, block_fees) = single_tx_block
        .chain_value_pool_change_and_fees(
            &coinbase_only_spent,
            DeferredPoolBalanceChange::zero(),
            &network,
            ValueBalance::zero(),
        )
        .expect("valid block value pool change");
    assert_eq!(block_fees, Some(amount(15_000)));
}

/// An unvalidated non-coinbase V7 transaction with a positive `FEE` delta is rejected with
/// [`ValueBalanceError::Total`] rather than silently treated as zero.
#[test]
fn v7_non_coinbase_positive_fee_delta_is_rejected() {
    let _init_guard = zebra_test::init();
    let empty_utxos: HashMap<OutPoint, transparent::Utxo> = HashMap::new();

    // Transparent delta = -10,000, FEE delta = +10,000 (sums to 0 so `freeze` succeeds,
    // though `check_v7_consensus_rules` rejects the positive non-coinbase fee delta).
    let invalid_tx = build_v7_with_deltas(
        Vec::new(),
        vec![legacy_output(10_000)],
        Vec::new(),
        Vec::new(),
        &[
            (BundleType::TRANSPARENT, -10_000),
            (BundleType::FEE, 10_000),
        ],
    );
    assert!(invalid_tx.check_v7_consensus_rules().is_err());
    assert!(matches!(
        invalid_tx.miner_fee(&empty_utxos),
        Err(ValueBalanceError::Total(_))
    ));
}

/// Both V7 coinbase transactions (with zero or non-zero collected fees) and pre-V7 coinbase
/// transactions return `Ok(None)` from [`Transaction::miner_fee`].
#[test]
fn coinbase_transactions_return_none_from_miner_fee() {
    let _init_guard = zebra_test::init();
    let empty_utxos: HashMap<OutPoint, transparent::Utxo> = HashMap::new();
    let network = nu8_network();
    let height = Height(2);
    let subsidy = block_subsidy(height, &network).expect("subsidy exists");
    let address = TransparentSigningKey::random().address(network.kind());

    for collected_fees in [0, 10_000] {
        let spec = V7Coinbase {
            height,
            block_subsidy: subsidy,
            transaction_fees: amount(collected_fees),
            ..Default::default()
        };
        let payout = spec.payout().expect("valid payout");
        let v7_cb = Transaction::v7_coinbase(
            &network,
            &V7Coinbase {
                transparent_outputs: vec![(address, payout)],
                ..spec
            },
        )
        .expect("V7 coinbase builds");
        assert!(v7_cb.is_coinbase());
        assert_eq!(v7_cb.miner_fee(&empty_utxos), Ok(None));
    }

    let block: Block = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into()
        .expect("block vector deserializes");
    let legacy_cb = &block.transactions[0];
    assert!(legacy_cb.is_coinbase());
    assert_eq!(legacy_cb.miner_fee(&empty_utxos), Ok(None));
}

/// Pre-V7 non-coinbase transactions (including a pre-Overwinter Sprout transaction whose raw
/// version number is 7) derive their fee from `utxos` minus outputs.
#[test]
fn pre_v7_transactions_derive_miner_fee_from_utxos() {
    let _init_guard = zebra_test::init();
    let outpoint = legacy_outpoint(7);
    let inputs = vec![Input::PrevOut {
        outpoint,
        unlock_script: transparent::Script::new(&[0x51]),
        sequence: u32::MAX,
    }];
    let outputs = vec![legacy_output(40_000)];
    let lock_time = LockTime::unlocked();

    let mut sprout_7_bytes = Transaction::test_v2(inputs.clone(), outputs.clone(), lock_time)
        .zcash_serialize_to_vec()
        .expect("test_v2 serializes");
    sprout_7_bytes[0] = 7;
    let sprout_7: Transaction = sprout_7_bytes
        .zcash_deserialize_into()
        .expect("Sprout(7) deserializes");
    assert_eq!(sprout_7.version(), 7);
    assert_eq!(sprout_7.tx_version(), TxVersion::Sprout(7));

    let candidates = [
        Transaction::test_v1(inputs.clone(), outputs.clone(), lock_time),
        Transaction::test_v2(inputs.clone(), outputs.clone(), lock_time),
        sprout_7,
        Transaction::test_v3(inputs.clone(), outputs.clone(), lock_time, Height(10)),
        Transaction::test_v4(inputs.clone(), outputs.clone(), lock_time, Height(10)),
        Transaction::test_v5(
            NetworkUpgrade::Nu5,
            inputs.clone(),
            outputs.clone(),
            lock_time,
            Height(10),
        ),
        Transaction::test_v6(
            NetworkUpgrade::Nu6_3,
            inputs,
            outputs,
            lock_time,
            Height(10),
        ),
    ];

    let valid_utxos = HashMap::from([(
        outpoint,
        transparent::Utxo::new(legacy_output(50_000), Height(1), false),
    )]);
    let underfunded_utxos = HashMap::from([(
        outpoint,
        transparent::Utxo::new(legacy_output(30_000), Height(1), false),
    )]);

    for tx in &candidates {
        assert_eq!(
            tx.miner_fee(&valid_utxos),
            Ok(Some(amount(10_000))),
            "version {:?}",
            tx.tx_version()
        );
        assert!(
            matches!(
                tx.miner_fee(&underfunded_utxos),
                Err(ValueBalanceError::Total(_))
            ),
            "underfunded version {:?}",
            tx.tx_version()
        );
    }
}
