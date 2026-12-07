//! ZIP 248 (v7) transactions from zcash/zcash-test-vectors.

use std::sync::Arc;

use zcash_primitives::transaction::zip248::BundleType;

use crate::{
    block::Block,
    parameters::{Network, NetworkUpgrade},
    serialization::{SerializationError, ZcashDeserialize, ZcashDeserializeInto, ZcashSerialize},
    transaction::Transaction,
    Error,
};

#[allow(dead_code)]
#[rustfmt::skip]
mod invalid;
#[allow(dead_code)]
#[rustfmt::skip]
mod tx;

/// Checks the bytes and identifiers of each valid v7 vector.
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
        let rules = tx.check_v7_consensus_rules();
        check(&format!("rules: {rules:?}"), rules.is_ok());
    }

    assert!(failures.is_empty(), "{}", failures.join("\n"));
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

        // Zebra doesn't read the height of a V7 coinbase yet, which must not panic.
        assert_eq!(parsed.coinbase_height(), None);
        assert!(parsed
            .check_transaction_network_upgrade_consistency(&Network::Mainnet)
            .is_err());
    }

    assert!(coinbases > 0);
}

/// Zebra has no V7 signature hashes yet.
#[test]
fn v7_sighasher_is_an_error() {
    let _init_guard = zebra_test::init();

    let tx: Transaction = tx::TEST_VECTORS[0].tx.zcash_deserialize_into().unwrap();
    assert!(matches!(
        tx.sighasher(NetworkUpgrade::Nu8, Arc::new(vec![])),
        Err(Error::Conversion(error)) if error == "v7 signature hashes are not supported yet"
    ));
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
