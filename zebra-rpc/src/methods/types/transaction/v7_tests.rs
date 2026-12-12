//! Verbose RPC output for [ZIP 248] v7 transactions.
//!
//! [ZIP 248]: https://zips.z.cash/zip-0248

use zebra_chain::transparent::{PqFormat, PqScheme, PQ_COMMITMENT_LEN};
use zebra_chain::{
    block::Height,
    transaction::LockTime,
    transparent::{self, Input, OutPoint, Output, PqInput, PqLock, PqOutput},
};

use super::*;

fn output(zatoshis: i64) -> Output {
    Output {
        value: zatoshis.try_into().expect("valid amount"),
        lock_script: transparent::Script::new(&[0x51]),
    }
}

fn legacy_input() -> Input {
    Input::PrevOut {
        outpoint: OutPoint {
            hash: transaction::Hash([1; 32]),
            index: 0,
        },
        unlock_script: transparent::Script::new(&[0x51]),
        sequence: u32::MAX,
    }
}

fn pq_input() -> PqInput {
    PqInput {
        outpoint: OutPoint {
            hash: transaction::Hash([2; 32]),
            index: 3,
        },
        sequence: 7,
        unlock_script: transparent::Script::new(&[0x05, 1, 2, 3, 4, 5]),
    }
}

fn pq_output(zatoshis: i64, commitment: u8) -> PqOutput {
    PqOutput {
        value: zatoshis.try_into().expect("valid amount"),
        lock: PqLock {
            format: PqFormat::ZERO,
            scheme: PqScheme::BONSAI,
            commitment: [commitment; PQ_COMMITMENT_LEN],
        },
    }
}

fn v7(
    inputs: Vec<Input>,
    outputs: Vec<Output>,
    pq_inputs: Vec<PqInput>,
    pq_outputs: Vec<PqOutput>,
) -> Arc<Transaction> {
    Arc::new(Transaction::test_v7(
        inputs,
        outputs,
        pq_inputs,
        pq_outputs,
        LockTime::unlocked(),
        Height(1_000),
    ))
}

/// The verbose output of `tx` as a mined transaction.
fn transaction_object(tx: Arc<Transaction>) -> TransactionObject {
    TransactionObject::from_transaction(
        tx.clone(),
        Some(Height(1_000)),
        Some(1),
        &Network::Mainnet,
        None,
        None,
        Some(true),
        tx.hash(),
    )
}

fn transaction_json(tx: Arc<Transaction>) -> serde_json::Value {
    serde_json::to_value(transaction_object(tx)).expect("the transaction object serializes")
}

/// A v7 transaction without PQ entries has no `pqvin` or `pqvout` field.
#[test]
fn v7_transparent_transaction_object() {
    let _init_guard = zebra_test::init();
    let tx = v7(vec![legacy_input()], vec![output(90_000)], vec![], vec![]);

    let json = transaction_json(tx);
    assert_eq!(json["version"], 7);
    assert!(json.get("pqvin").is_none());
    assert!(json.get("pqvout").is_none());
    // Sorted, so that the snapshot doesn't depend on whether a crate in the build turns on
    // `serde_json`'s `preserve_order` feature.
    insta::with_settings!({sort_maps => true}, {
        insta::assert_json_snapshot!("v7_transparent_transaction", json);
    });
}

/// A v7 transaction lists its PQ inputs in `pqvin` and its PQ outputs in `pqvout`.
#[test]
fn v7_pq_transaction_object() {
    let _init_guard = zebra_test::init();
    let tx = v7(
        vec![legacy_input()],
        vec![output(40_000), output(30_000)],
        vec![pq_input()],
        vec![pq_output(20_000, 0xaa), pq_output(10_000, 0xbb)],
    );

    let json = transaction_json(tx);
    assert_eq!(json["vin"].as_array().map(Vec::len), Some(1));
    assert_eq!(json["vout"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        json["pqvin"],
        serde_json::json!([{
            "txid": transaction::Hash([2; 32]).encode_hex::<String>(),
            "vout": 3,
            "scriptSig": { "hex": "050102030405" },
            "sequence": 7,
        }])
    );
    assert_eq!(
        json["pqvout"][0],
        serde_json::json!({
            "value": 0.0002,
            "valueZat": 20_000,
            "n": 2,
            "parameterSet": "bonsai",
            "format": 0,
            "scheme": 1,
            "commitment": "aa".repeat(PQ_COMMITMENT_LEN),
        })
    );
    assert_eq!(json["pqvout"][1]["n"], 3);
    // Sorted, so that the snapshot doesn't depend on whether a crate in the build turns on
    // `serde_json`'s `preserve_order` feature.
    insta::with_settings!({sort_maps => true}, {
        insta::assert_json_snapshot!("v7_pq_transaction", json);
    });
}

/// Builds a balanced V7 transaction from `inputs`, `outputs`, `pq_inputs`, and `pq_outputs`
/// with explicit `transparent_delta`, `fee`, and `zip233_amount` value pool deltas.
fn balanced_v7(
    inputs: Vec<Input>,
    outputs: Vec<Output>,
    pq_inputs: Vec<PqInput>,
    pq_outputs: Vec<PqOutput>,
    transparent_delta: i64,
    fee: i64,
    zip233_amount: i64,
) -> Arc<Transaction> {
    use zcash_primitives::transaction::{
        zip248::{BundleId, BundleType, BundleVariant, ValuePoolDeltas},
        Authorized, TransactionData, TxVersion,
    };
    use zcash_protocol::value::ZatBalance;
    use zebra_chain::serialization::ZcashDeserializeInto;

    let unbalanced = v7(inputs, outputs, pq_inputs, pq_outputs);
    let unbalanced: &TransactionData<Authorized> = &unbalanced;
    let deltas = ValuePoolDeltas::from_entries(
        [
            (BundleType::TRANSPARENT, transparent_delta),
            (BundleType::FEE, -fee),
            (BundleType::ZIP233_NSM, -zip233_amount),
        ]
        .map(|(kind, value)| {
            (
                BundleId::new(kind, BundleVariant::DEFAULT),
                ZatBalance::from_i64(value).expect("test delta within ZatBalance range"),
            )
        }),
    )
    .expect("distinct bundle types");
    let data = TransactionData::from_parts_with_value_pool_deltas(
        TxVersion::V7,
        unbalanced.consensus_branch_id(),
        unbalanced.lock_time(),
        unbalanced.expiry_height(),
        deltas,
        unbalanced.transparent_bundle().cloned(),
        None,
        None,
        None,
        None,
        None,
        Default::default(),
    )
    .expect("valid V7 parts");

    let mut bytes = Vec::new();
    data.freeze()
        .expect("deltas sum to zero")
        .write(&mut bytes)
        .expect("serializable V7 transaction");
    let tx: Arc<Transaction> = bytes
        .zcash_deserialize_into()
        .expect("balanced V7 transaction deserializes");
    assert_eq!(tx.check_v7_consensus_rules(), Ok(()));
    tx
}

/// At `getblock` verbosity 3, a PQ input shows the PQ coin it spends, and the fee comes from the
/// V7 explicit fee entry (excluding any ZIP 233 burned amount) once every spent output is present.
#[test]
fn v7_pq_input_prevout_and_fee() {
    let _init_guard = zebra_test::init();
    // 50,000 + 15,000 spent, less 40,000 + 20,000 created = 5,000 transparent delta and fee.
    let tx = balanced_v7(
        vec![legacy_input()],
        vec![output(40_000)],
        vec![pq_input()],
        vec![pq_output(20_000, 0xaa)],
        5_000,
        5_000,
        0,
    );
    let legacy_outpoint = legacy_input().outpoint().expect("a previous output");
    let spent_utxos = HashMap::from([
        (
            legacy_outpoint,
            transparent::Utxo::new(output(50_000), Height(10), false),
        ),
        (
            pq_input().outpoint,
            transparent::Utxo::new_pq(pq_output(15_000, 0xdd), Height(20), true),
        ),
    ]);

    let mut object = transaction_object(tx.clone());
    object.add_prevouts(&tx, &spent_utxos, &Network::Mainnet);
    let json = serde_json::to_value(object).expect("the object serializes");

    assert_eq!(
        json["pqvin"][0]["prevout"],
        serde_json::json!({
            "generated": true,
            "height": 20,
            "value": 0.00015,
            "parameterSet": "bonsai",
            "format": 0,
            "scheme": 1,
            "commitment": "dd".repeat(PQ_COMMITMENT_LEN),
        })
    );
    assert_eq!(json["vin"][0]["prevout"]["value"], 0.0005);
    assert_eq!(json["fee"], 0.00005);

    // With a ZIP 233 removal (3,000 burned + 5,000 explicit fee from 8,000 transparent surplus),
    // verbosity 3 reports the explicit fee (0.00005 ZEC) and still omits `fee` when any spent
    // output is missing.
    let burning_tx = balanced_v7(
        vec![legacy_input()],
        vec![output(37_000)],
        vec![pq_input()],
        vec![pq_output(20_000, 0xaa)],
        8_000,
        5_000,
        3_000,
    );
    let mut with_burn = transaction_object(burning_tx.clone());
    with_burn.add_prevouts(&burning_tx, &spent_utxos, &Network::Mainnet);
    assert_eq!(
        serde_json::to_value(with_burn).expect("serializes")["fee"],
        0.00005
    );

    let mut missing_pq = transaction_object(burning_tx.clone());
    missing_pq.add_prevouts(
        &burning_tx,
        &HashMap::from([(
            legacy_outpoint,
            transparent::Utxo::new(output(50_000), Height(10), false),
        )]),
        &Network::Mainnet,
    );
    assert_eq!(missing_pq.fee(), None);
}

/// A PQ-only transaction has an empty `vout`, and its first PQ output has `n` 0.
#[test]
fn v7_pq_only_transaction_object() {
    let _init_guard = zebra_test::init();
    let tx = v7(
        vec![],
        vec![],
        vec![pq_input()],
        vec![pq_output(5_000, 0xcc)],
    );

    let json = transaction_json(tx);
    assert_eq!(json["vout"], serde_json::json!([]));
    assert_eq!(json["pqvout"][0]["n"], 0);
    // Sorted, so that the snapshot doesn't depend on whether a crate in the build turns on
    // `serde_json`'s `preserve_order` feature.
    insta::with_settings!({sort_maps => true}, {
        insta::assert_json_snapshot!("v7_pq_only_transaction", json);
    });
}

/// PQ output `j` has the index `k + j`, where `k` is the number of legacy outputs,
/// because that is its outpoint index.
#[test]
fn pq_output_index_is_legacy_output_count_plus_position() {
    let _init_guard = zebra_test::init();

    for legacy_count in 0..4usize {
        for pq_count in 1..4usize {
            let tx = v7(
                vec![legacy_input()],
                (0..legacy_count).map(|_| output(1_000)).collect(),
                vec![],
                (0..pq_count).map(|j| pq_output(1_000, j as u8)).collect(),
            );
            let object = transaction_object(tx);

            assert_eq!(object.outputs.len(), legacy_count);
            assert_eq!(object.pq_outputs.len(), pq_count);
            for (j, pq_output) in object.pq_outputs.iter().enumerate() {
                assert_eq!(
                    pq_output.n as usize,
                    legacy_count + j,
                    "{legacy_count} legacy outputs, PQ output {j}"
                );
            }
        }
    }
}

/// A PQ output with a format and scheme that consensus rules do not define reports
/// the parameter set `unknown` and its raw bytes.
///
/// `zcash_primitives` doesn't read a transaction with such an output, so this checks the
/// output object directly.
#[test]
fn undefined_pq_lock_is_reported_as_unknown() {
    let _init_guard = zebra_test::init();
    let mut undefined = pq_output(1_000, 0xdd);
    undefined.lock.scheme = PqScheme::from_u8(9);

    let json = serde_json::to_value(super::PqOutput::from_output(&undefined, 0))
        .expect("a PQ output object serializes");
    assert_eq!(json["parameterSet"], "unknown");
    assert_eq!(json["scheme"], 9);
}
