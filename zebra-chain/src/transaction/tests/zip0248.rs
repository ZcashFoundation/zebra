//! ZIP 248 (v7) transactions from zcash/zcash-test-vectors.

use std::sync::Arc;

use zcash_primitives::transaction::{zip248::BundleType, V7ConsensusError};

use crate::{
    block::Block,
    parameters::NetworkUpgrade,
    serialization::{SerializationError, ZcashDeserialize, ZcashDeserializeInto, ZcashSerialize},
    transaction::{HashType, SigHash, SigHasher, Transaction},
    transparent, Error,
};

#[allow(dead_code)]
#[rustfmt::skip]
mod invalid;
#[allow(dead_code)]
#[rustfmt::skip]
mod pq;
#[allow(dead_code)]
#[rustfmt::skip]
mod tx;

/// Checks the bytes, identifiers and every signature hash of each valid v7 vector.
#[test]
fn zip248_valid_vectors() {
    let _init_guard = zebra_test::init();
    let mut failures = Vec::new();

    for test in tx::TEST_VECTORS {
        let name = test.scenario;
        let mut check = |what: &str, ok: bool| {
            if !ok {
                failures.push(format!("{name}: {what}"));
            }
        };

        let tx: Transaction = match test.tx.zcash_deserialize_into() {
            Ok(tx) => tx,
            Err(error) => {
                check(&format!("parse: {error}"), false);
                continue;
            }
        };
        check(
            "round trip",
            tx.zcash_serialize_to_vec().expect("serializes") == test.tx,
        );
        check("txid", tx.hash().0 == test.txid);
        check(
            "auth digest",
            tx.auth_digest().map(|digest| digest.0) == Some(test.auth_digest),
        );
        // The vectors predate the ZIP 219 rules, which `zcash_primitives` checks for every V7
        // transaction, so the two that pay into the Sapling pool break them.
        let rules = tx.check_v7_consensus_rules();
        let rules_ok = match name {
            "sapling_shield_0spend_1out" => matches!(
                rules,
                Err(V7ConsensusError::SaplingPoolBalanceNegative { .. })
            ),
            "coinbase_shielded_outputs" => {
                matches!(rules, Err(V7ConsensusError::CoinbaseSaplingOutputs { .. }))
            }
            _ => rules.is_ok(),
        };
        check(&format!("rules: {rules:?}"), rules_ok);

        let spent: Vec<_> = test
            .amounts
            .iter()
            .zip(test.script_pubkeys)
            .map(|(amount, script)| transparent::Output {
                value: (*amount).try_into().expect("valid amount"),
                lock_script: transparent::Script::new(script),
            })
            .collect();
        // Every signature hash commits to the post-quantum (PQ) coins that the transaction spends,
        // with the outpoint of each.
        let pq_spent: Vec<_> = tx
            .pq_spent_outpoints()
            .zip(
                test.pq_spent_coins
                    .iter()
                    .map(|coin| pq_coin((*coin).try_into().expect("a PQ coin is 42 bytes"))),
            )
            .collect();
        let hasher = match SigHasher::new(
            &tx,
            NetworkUpgrade::Nu8,
            Arc::new(spent),
            Arc::new(pq_spent),
        ) {
            Ok(hasher) => hasher,
            Err(error) => {
                check(&format!("sighasher: {error:?}"), false);
                continue;
            }
        };

        for (index, expected) in test.transparent_sighashes.iter().enumerate() {
            let script_code = test.script_pubkeys[index].to_vec();
            let sighash = hasher.sighash(HashType::ALL, Some((index, script_code)));
            check("transparent sighash", sighash.0 == *expected);
        }

        let mut shielded = |pool: &str,
                            actual: Option<(Vec<SigHash>, SigHash)>,
                            spends: &[[u8; 32]],
                            binding: Option<[u8; 32]>| {
            let actual = actual.map(|(spends, binding)| {
                (spends.iter().map(|s| s.0).collect::<Vec<_>>(), binding.0)
            });
            let expected = binding.map(|binding| (spends.to_vec(), binding));
            check(&format!("{pool} sighashes"), actual == expected);
        };
        shielded(
            "sapling",
            hasher.v7_sapling_sighashes(),
            test.sapling_spend_sighashes,
            test.sapling_binding_sighash,
        );
        shielded(
            "orchard",
            hasher.v7_orchard_sighashes(),
            test.orchard_spend_sighashes,
            test.orchard_binding_sighash,
        );
        shielded(
            "ironwood",
            hasher.v7_ironwood_sighashes(),
            test.ironwood_spend_sighashes,
            test.ironwood_binding_sighash,
        );
    }

    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Checks the bytes, identifiers and signature hashes of each post-quantum corpus vector. The
/// signature hashes of the legacy inputs and of the post-quantum (PQ) inputs commit to the PQ
/// coins that the transaction spends. Also checks the message that each PQ signature signs.
#[test]
fn zip248_pq_vectors() {
    let _init_guard = zebra_test::init();

    let mut pq_signatures = 0;
    for test in pq::TEST_VECTORS {
        let name = test.name;
        let tx: Transaction = test.tx.zcash_deserialize_into().expect(name);
        assert_eq!(tx.zcash_serialize_to_vec().expect(name), test.tx, "{name}");
        assert_eq!(tx.hash().0, test.txid, "{name}");
        assert_eq!(
            tx.auth_digest().map(|d| d.0),
            Some(test.auth_digest),
            "{name}"
        );
        let rules = tx.check_v7_consensus_rules();
        assert!(rules.is_ok(), "{name}: {rules:?}");

        let spent: Vec<_> = test
            .amounts
            .iter()
            .zip(test.script_pubkeys)
            .map(|(amount, script)| transparent::Output {
                value: (*amount).try_into().expect("valid amount"),
                lock_script: transparent::Script::new(script),
            })
            .collect();
        let pq_spent: Vec<_> = tx
            .pq_spent_outpoints()
            .zip(test.pq_spent_outputs.iter().map(pq_coin))
            .collect();
        let hasher = SigHasher::new(
            &tx,
            NetworkUpgrade::Nu8,
            Arc::new(spent.clone()),
            Arc::new(pq_spent.clone()),
        )
        .expect(name);
        let labels: Vec<_> = test
            .signature_labels
            .split(';')
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(labels.len(), test.signature_digests.len(), "{name}");
        for (label, expected) in labels.iter().zip(test.signature_digests) {
            let sighash = match label.split_once(' ') {
                Some(("t", index)) => {
                    let index: usize = index.parse().expect("a legacy input index");
                    let script_code = test.script_pubkeys[index].to_vec();
                    hasher.sighash(HashType::ALL, Some((index, script_code)))
                }
                Some(("pq", index)) => {
                    pq_signatures += 1;
                    let index = index.parse().expect("a PQ input index");
                    let sighash = hasher
                        .v7_pq_input_sighash(index)
                        .expect("the transaction has this PQ input");

                    // A PQ signature signs this sighash, with the context `ZcashT` (ZIP 273).
                    sighash
                }
                _ => panic!("{name}: unknown signature label {label}"),
            };
            assert_eq!(sighash.0, *expected, "{name} {label}");
        }
        assert_eq!(hasher.v7_pq_input_sighash(pq_spent.len()), None, "{name}");

        // Without the PQ coins, a transaction that spends them has no signature hashes.
        if !pq_spent.is_empty() {
            let missing = SigHasher::new(
                &tx,
                NetworkUpgrade::Nu8,
                Arc::new(spent),
                Arc::new(pq_spent[1..].to_vec()),
            );
            assert!(missing.is_err(), "{name}");
        }
    }

    // The MIXED and PQ_ONLY vectors each sign two PQ inputs.
    assert_eq!(pq_signatures, 4);
}

/// Decodes a spent PQ coin of the post-quantum corpus: its value, then its format, scheme and
/// commitment.
fn pq_coin(encoded: &[u8; 42]) -> transparent::PqOutput {
    let (value, lock) = encoded.split_at(8);
    let value = i64::from_le_bytes(value.try_into().expect("8 bytes"));
    let lock = transparent::PqLock::from_lookup_key(lock.try_into().expect("34 bytes"))
        .expect("the corpus spends coins with defined locks");

    transparent::PqOutput::new(value.try_into().expect("valid amount"), lock)
}

/// Checks that each invalid v7 vector fails to parse, or fails the rules that need no chain state.
#[test]
fn zip248_invalid_vectors() {
    let _init_guard = zebra_test::init();

    let accepted: Vec<_> = invalid::TEST_VECTORS
        .iter()
        .filter(|test| {
            test.tx
                .zcash_deserialize_into::<Transaction>()
                .is_ok_and(|tx| tx.check_v7_consensus_rules().is_ok())
        })
        .map(|test| test.name)
        .collect();
    assert!(accepted.is_empty(), "accepted: {accepted:?}");
}

/// A map with more entries than registered bundle types is rejected before its entries are read.
#[test]
fn v7_map_entries_are_limited() {
    let _init_guard = zebra_test::init();

    assert!(BundleType::new(6).is_some_and(|last| last.is_known()));
    assert!(BundleType::new(7).is_some_and(|next| !next.is_known()));

    let header = hex::decode("0700008020a387879230e14200000000").expect("valid hex");
    // The deltas, the effecting bundles and the authorizing bundles.
    for map in 0..3 {
        for entries in [7, 8, 0x7f] {
            let mut bytes = header.clone();
            bytes.extend(vec![0; map]); // the maps before it are empty
            bytes.push(entries);
            let mut reader = &bytes[..];
            let error = Transaction::zcash_deserialize(&mut reader).expect_err("no entries");
            assert_eq!(
                matches!(
                    error,
                    SerializationError::Parse("v7 transaction has too many bundles")
                ),
                entries > 7,
                "map {map} with {entries} entries: {error}"
            );
        }
    }
}

/// A signature with an unknown sighash version fails to parse, because it can't be written back.
#[test]
fn v7_unknown_sighash_version_is_rejected() {
    let _init_guard = zebra_test::init();

    let test = invalid::TEST_VECTORS
        .iter()
        .find(|test| test.name == "transparent_undefined_sighash_variant")
        .expect("the vector exists");
    assert!(matches!(
        test.tx.zcash_deserialize_into::<Transaction>(),
        Err(SerializationError::Parse(
            "v7 transaction has an unsupported bundle or sighash version"
        ))
    ));
}

/// V7 transactions need a NU8 or later consensus branch ID.
#[test]
fn v7_needs_a_nu8_branch_id() {
    let _init_guard = zebra_test::init();

    let mut bytes = tx::TEST_VECTORS[0].tx.to_vec();
    bytes[8..12].copy_from_slice(&0x7719_0ad9_u32.to_le_bytes()); // NU7
    assert!(matches!(
        Transaction::zcash_deserialize(&bytes[..]),
        Err(SerializationError::Parse(
            "v7 transaction must have a NU8 or later consensus branch ID"
        ))
    ));
}

/// A V7 transaction that parses can always be written back and identified, because the rest of
/// Zebra expects that to succeed.
#[test]
fn parsed_v7_can_be_serialized() {
    let _init_guard = zebra_test::init();
    let mut parsed = 0;

    for test in tx::TEST_VECTORS {
        // Change up to 200 bytes of each vector, spread over its length.
        for index in (0..test.tx.len()).step_by(test.tx.len().div_ceil(200)) {
            for change in [0x01, 0x80, 0xff] {
                let mut bytes = test.tx.to_vec();
                bytes[index] ^= change;
                let mut reader = &bytes[..];
                let Ok(tx) = Transaction::zcash_deserialize(&mut reader) else {
                    continue;
                };
                let consumed = bytes.len() - reader.len();
                assert_eq!(tx.zcash_serialize_to_vec().unwrap(), bytes[..consumed]);
                let _ = tx.unmined_id();
                parsed += 1;
            }
        }
    }

    assert!(parsed > 1000, "only {parsed} changed transactions parsed");
}

/// Checks that a V7 coinbase round-trips in a block, and is not a valid non-coinbase.
#[test]
fn v7_coinbase_in_a_block() {
    let _init_guard = zebra_test::init();

    let mut block: Block = zebra_test::vectors::BLOCK_MAINNET_1046400_BYTES
        .zcash_deserialize_into()
        .expect("valid block");
    let mut coinbases = 0;

    for test in tx::TEST_VECTORS {
        let tx: Arc<Transaction> = test.tx.zcash_deserialize_into().expect("valid vector");
        assert_eq!(tx.is_coinbase(), tx.coinbase_bundle().is_some());
        assert_eq!(tx.is_valid_non_coinbase(), !tx.is_coinbase());
        if !tx.is_coinbase() {
            continue;
        }
        coinbases += 1;

        block.transactions[0] = tx;
        let bytes = block.zcash_serialize_to_vec().expect("serializes");
        let parsed: Block = bytes.zcash_deserialize_into().expect("parses");
        assert_eq!(parsed.transactions[0].hash().0, test.txid);
        assert_eq!(parsed.auth_data_root(), block.auth_data_root());

        let height = parsed.transactions[0]
            .coinbase_bundle()
            .map(|bundle| u32::from(bundle.block_height()));
        assert_eq!(parsed.coinbase_height().map(|height| height.0), height);
    }

    assert!(coinbases > 0);
}

/// Each shielded signature of a V7 transaction has its own sighash, so asking for a shared one is
/// an error.
#[test]
fn v7_has_no_shared_sighash() {
    let _init_guard = zebra_test::init();

    let tx: Transaction = tx::TEST_VECTORS[0].tx.zcash_deserialize_into().unwrap();
    assert!(matches!(
        tx.sighash(NetworkUpgrade::Nu8, HashType::ALL, Arc::new(vec![]), Arc::new(Vec::new()), None),
        Err(Error::Conversion(error)) if error == "a V7 transaction has no shared shielded sighash"
    ));
}

/// ZIP 248 defines V7 transparent signature digests only for `SIGHASH_ALL`, so `Transaction::sighash`
/// rejects any other `HashType` instead of silently returning the `SIGHASH_ALL` digest.
#[test]
fn v7_transparent_sighash_requires_sighash_all() {
    let _init_guard = zebra_test::init();

    let vector = &tx::TEST_VECTORS[0];
    assert_eq!(vector.scenario, "transparent_1in_1out");
    let tx: Transaction = vector.tx.zcash_deserialize_into().expect("valid vector");
    let prev_outputs = Arc::new(vec![transparent::Output {
        value: vector.amounts[0].try_into().expect("valid amount"),
        lock_script: transparent::Script::new(vector.script_pubkeys[0]),
    }]);
    let pq_spent = Arc::new(Vec::new());
    let script_code = vector.script_pubkeys[0].to_vec();

    let all_digest = tx
        .sighash(
            NetworkUpgrade::Nu8,
            HashType::ALL,
            prev_outputs.clone(),
            pq_spent.clone(),
            Some((0, script_code.clone())),
        )
        .expect("SIGHASH_ALL is supported on V7 transparent inputs");
    assert_eq!(all_digest.0, vector.transparent_sighashes[0]);

    for hash_type in [
        HashType::NONE,
        HashType::SINGLE,
        HashType::ANYONECANPAY,
        HashType::ALL_ANYONECANPAY,
        HashType::NONE_ANYONECANPAY,
        HashType::SINGLE_ANYONECANPAY,
    ] {
        let result = tx.sighash(
            NetworkUpgrade::Nu8,
            hash_type,
            prev_outputs.clone(),
            pq_spent.clone(),
            Some((0, script_code.clone())),
        );
        assert!(
            matches!(
                result,
                Err(Error::Conversion(ref msg)) if msg == "V7 transparent inputs only support SIGHASH_ALL"
            ),
            "expected Err for {hash_type:?}, got {result:?}"
        );
    }
}

/// Every truncation of a V7 transaction is an end of file error.
#[test]
fn truncated_v7_is_an_eof_error() {
    let _init_guard = zebra_test::init();

    let bytes = tx::TEST_VECTORS[0].tx;
    for len in 0..bytes.len() {
        assert!(matches!(
            Transaction::zcash_deserialize(&bytes[..len]),
            Err(SerializationError::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof
        ));
    }
}

/// Returns the `pq-mixed` transaction of zcash/zcash-test-vectors#151, which only publishes its
/// digests. It is encoded by hand from ZIP 248.
fn pq_mixed() -> Vec<u8> {
    let outpoint = |byte: u8, index: u32| [&[byte; 32][..], &index.to_le_bytes()].concat();
    let effects = [
        &[1][..],
        &outpoint(0x11, 2),
        &3_u32.to_le_bytes(),
        &[1],
        &4000_i64.to_le_bytes(),
        &[1, 0x51],
        &[2],
        &outpoint(0x22, 4),
        &5_u32.to_le_bytes(),
        &outpoint(0x33, 6),
        &7_u32.to_le_bytes(),
        &[1],
        &7000_i64.to_le_bytes(),
        &[0, 1],
        &[0x66; 32],
        &8_u32.to_le_bytes(), // lock time
    ]
    .concat();

    [
        &hex::decode("0700008020a387879230e14264000000").expect("valid hex")[..],
        &[2, 0, 0],
        &1000_i64.to_le_bytes(),
        &[5, 0],
        &(-1000_i64).to_le_bytes(),
        &[
            1,
            0,
            0,
            u8::try_from(effects.len()).expect("under 253 bytes"),
        ],
        &effects,
        &[1, 0, 0, 12],
        &[1, 0, 1, 0x51].repeat(3),
    ]
    .concat()
}

/// Zebra reads and writes a transaction with legacy and post-quantum (PQ) inputs and outputs, and
/// gets the independent identifiers of zcash/zcash-test-vectors#151.
#[test]
fn pq_mixed_matches_the_independent_digests() {
    let _init_guard = zebra_test::init();

    let bytes = pq_mixed();
    let tx: Transaction = bytes.zcash_deserialize_into().expect("valid transaction");
    assert_eq!(tx.zcash_serialize_to_vec().expect("serializes"), bytes);
    assert_eq!(
        hex::encode(tx.hash().0),
        "3ce27c35d8907ed6ff76275e03cfba3bcc04c4d95124132e4019af0918a6461c"
    );
    assert_eq!(
        hex::encode(tx.auth_digest().expect("v7 has one").0),
        "e7f53fdc2b41a2b106738969a901746c30cdceabe8e3183e75bc55dd676aad40"
    );
    assert_eq!(tx.check_v7_consensus_rules(), Ok(()));
    assert!(tx.has_pq_transparent_data());
    assert_eq!((tx.inputs().len(), tx.outputs().len()), (1, 1));
}

/// Malformed PQ lists and huge PQ counts are parse errors, and what Zebra does with a transaction
/// before it verifies it never panics, whatever bytes a peer sends.
#[test]
fn malformed_pq_data_does_not_panic() {
    use crate::transaction::UnminedTx;

    let _init_guard = zebra_test::init();

    let bytes = pq_mixed();
    let mut parsed = 0;
    for index in 16..bytes.len() {
        for value in 0..=u8::MAX {
            let mut bytes = bytes.clone();
            bytes[index] = value;
            let mut reader = &bytes[..];
            let Ok(tx) = Transaction::zcash_deserialize(&mut reader) else {
                continue;
            };
            let consumed = bytes.len() - reader.len();
            assert_eq!(tx.zcash_serialize_to_vec().unwrap(), bytes[..consumed]);
            let _ = tx.check_v7_consensus_rules();
            let _ = (tx.to_string(), format!("{tx:?}"), tx.lock_time());
            let _ = (tx.has_pq_transparent_data(), tx.inputs(), tx.outputs());
            let has_inputs = tx.transparent_bundle().is_some_and(|b| b.has_inputs());
            assert_eq!(
                SigHasher::new(&tx, NetworkUpgrade::Nu8, Arc::new(vec![]), Arc::new(vec![]))
                    .is_err(),
                has_inputs
            );
            let _ = UnminedTx::from(Arc::new(tx));
            parsed += 1;
        }
    }
    assert!(parsed > 10_000, "only {parsed} changed transactions parsed");

    // The PQ input count is after the legacy lists, and the output count after the two inputs.
    // The effecting data starts after the header, the deltas, and the bundle's count, ID and length.
    let effects = 16 + 21 + 4;
    for (count_at, expected) in [(effects + 52, 2), (effects + 52 + 81, 1)] {
        assert_eq!(bytes[count_at], expected);
        for count in [
            &[0xfe, 0xff, 0xff, 0xff, 0x01][..], // the largest CompactSize, 0x01ffffff
            &[0xfe, 0xff, 0xff, 0xff, 0xff],
            &[0xff; 9],
        ] {
            let mut bytes = bytes.clone();
            bytes[effects - 1] += u8::try_from(count.len() - 1).unwrap();
            bytes.splice(count_at..=count_at, count.iter().copied());
            assert!(Transaction::zcash_deserialize(&bytes[..]).is_err());
        }
    }
}

/// Records where each invalid PQ field is rejected. `zcash_primitives` can't represent an unknown
/// format, so that is a parse error, but it can represent an unknown scheme.
#[test]
fn invalid_pq_fields_are_rejected() {
    let _init_guard = zebra_test::init();

    let effects = 16 + 21 + 4;
    let output = effects + 52 + 81 + 1;
    let auth = effects + 180 + 4;
    for (name, range, value, parses) in [
        ("format", output + 8..output + 9, 1, false),
        ("scheme", output + 9..output + 10, 2, true),
        ("value", output + 7..output + 8, 0x80, false),
        ("sighash version", auth + 5..auth + 6, 1, false),
    ] {
        let mut bytes = pq_mixed();
        bytes[range].fill(value);
        let tx = Transaction::zcash_deserialize(&bytes[..]);
        assert_eq!(tx.is_ok(), parses, "{name}");
        assert!(
            tx.is_err() || tx.unwrap().check_v7_consensus_rules().is_err(),
            "{name}"
        );
    }

    let mut bytes = pq_mixed();
    let prevout = effects + 53;
    bytes[prevout..prevout + 32].fill(0);
    bytes[prevout + 32..prevout + 36].fill(0xff);
    assert!(Transaction::zcash_deserialize(&bytes[..]).is_err());
}

/// Two V7 transactions (and blocks containing them) that share the same `txid` but carry distinct
/// authorizing data (`auth_digest`), such as different post-quantum unlock scripts, are not equal.
#[test]
fn v7_transactions_with_distinct_auth_digests_are_not_equal() {
    use crate::{
        block::Height,
        transaction::{Hash, LockTime},
        transparent::{PqFormat, PqInput, PqLock, PqOutput, PqScheme, PQ_COMMITMENT_LEN},
    };

    let _init_guard = zebra_test::init();

    let tx_with_pq_script = |unlock_byte: u8| {
        Transaction::test_v7(
            Vec::new(),
            Vec::new(),
            vec![PqInput {
                outpoint: transparent::OutPoint {
                    hash: Hash([0x22; 32]),
                    index: 0,
                },
                sequence: u32::MAX,
                unlock_script: transparent::Script::new(&[unlock_byte]),
            }],
            vec![PqOutput::new(
                4000.try_into().expect("valid amount"),
                PqLock {
                    format: PqFormat::ZERO,
                    scheme: PqScheme::BONSAI,
                    commitment: [0x09; PQ_COMMITMENT_LEN],
                },
            )],
            LockTime::unlocked(),
            Height(20),
        )
    };

    let tx_a = tx_with_pq_script(0x51);
    let tx_b = tx_with_pq_script(0x52);

    assert_eq!(tx_a.hash(), tx_b.hash());
    assert_ne!(tx_a.auth_digest(), tx_b.auth_digest());
    assert_eq!(tx_a, tx_a.clone());
    assert_ne!(tx_a, tx_b);

    let base_block: Block = zebra_test::vectors::BLOCK_MAINNET_1046400_BYTES
        .zcash_deserialize_into()
        .expect("valid block");
    let mut block_a = base_block.clone();
    let mut block_b = base_block;
    block_a.transactions.push(Arc::new(tx_a));
    block_b.transactions.push(Arc::new(tx_b));

    assert_eq!(block_a.hash(), block_b.hash());
    assert_ne!(block_a.auth_data_root(), block_b.auth_data_root());
    assert_ne!(block_a, block_b);
}
