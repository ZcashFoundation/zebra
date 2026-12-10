//! Tests for [`Transaction::signed_transparent`], `Transaction::signed_transparent_v7`,
//! `Transaction::v7_coinbase` and the post-quantum (PQ) signing helpers.
//!
//! Signature validity is not checked here before V7: the regtest integration test in `zebrad`
//! sends those transactions through consensus verification, which is the only oracle that
//! counts. The tests of `zebra-consensus` send a V7 transaction through its verifiers, and the
//! V7 test here also checks the signature itself.

use crate::{
    amount::Amount,
    block::Height,
    parameters::{testnet::ConfiguredActivationHeights, Network, NetworkKind, NetworkUpgrade},
    serialization::{ZcashDeserializeInto, ZcashSerialize},
    transaction::{self, Transaction, TransparentSigningKey},
    transparent,
};

/// ZIP-317 conventional fee for a transaction with two logical actions.
const TWO_ACTION_FEE: i64 = 10_000;

#[test]
fn signed_transparent_pays_outputs_fee_and_change() {
    let _init_guard = zebra_test::init();

    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            nu5: Some(1),
            ..Default::default()
        }
        .into(),
    );
    let key = TransparentSigningKey::random();
    let recipient = TransparentSigningKey::random().address(NetworkKind::Regtest);

    let outpoint = transparent::OutPoint {
        hash: transaction::Hash([1; 32]),
        index: 3,
    };
    let coin = transparent::Output {
        value: Amount::try_from(100_000_000).expect("valid amount"),
        lock_script: key.address(NetworkKind::Regtest).script(),
    };
    let send_amount = Amount::try_from(30_000_000).expect("valid amount");

    let tx = Transaction::signed_transparent(
        &network,
        Height(10),
        &key,
        &[(outpoint, coin.clone())],
        &[(recipient, send_amount)],
    )
    .expect("a funded transparent spend must build");

    assert_eq!(
        tx.version(),
        5,
        "NU5 is active, so the transaction must be v5"
    );
    assert_eq!(tx.network_upgrade(), Some(NetworkUpgrade::Nu5));
    assert_eq!(
        tx.expiry_height(),
        Some(Height(50)),
        "default expiry delta is 40 blocks"
    );

    let inputs = tx.inputs();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].outpoint(), Some(outpoint));

    let outputs = tx.outputs();
    assert_eq!(outputs.len(), 2, "one recipient plus change");
    assert_eq!(outputs[0].value, send_amount);
    assert_eq!(outputs[0].lock_script, recipient.script());
    assert_eq!(
        outputs[1].lock_script, coin.lock_script,
        "change returns to the signing key"
    );

    let fee = coin.value.zatoshis() - outputs.iter().map(|o| o.value.zatoshis()).sum::<i64>();
    assert_eq!(
        fee, TWO_ACTION_FEE,
        "exactly the ZIP-317 conventional fee is paid"
    );

    let round_trip: Transaction = tx
        .zcash_serialize_to_vec()
        .expect("serializes")
        .zcash_deserialize_into()
        .expect("deserializes");
    assert_eq!(round_trip, tx);
}

#[test]
fn signed_transparent_rejects_underfunded_spend() {
    let _init_guard = zebra_test::init();

    let network = Network::new_regtest(Default::default());
    let key = TransparentSigningKey::random();
    let address = key.address(NetworkKind::Regtest);

    let coin = transparent::Output {
        value: Amount::try_from(TWO_ACTION_FEE).expect("valid amount"),
        lock_script: address.script(),
    };

    let result = Transaction::signed_transparent(
        &network,
        Height(10),
        &key,
        &[(
            transparent::OutPoint::from_usize(transaction::Hash([2; 32]), 0),
            coin,
        )],
        &[(address, Amount::try_from(1).expect("valid amount"))],
    );

    assert!(
        result.is_err(),
        "inputs that cannot cover outputs plus fee must be rejected"
    );
}

#[test]
fn signed_transparent_rejects_dust_change() {
    let _init_guard = zebra_test::init();

    let network = Network::new_regtest(Default::default());
    let key = TransparentSigningKey::random();
    let address = key.address(NetworkKind::Regtest);

    // Leaves 10 zatoshis of change, below the P2PKH dust threshold.
    let coin = transparent::Output {
        value: Amount::try_from(TWO_ACTION_FEE + 100_000 + 10).expect("valid amount"),
        lock_script: address.script(),
    };

    let result = Transaction::signed_transparent(
        &network,
        Height(10),
        &key,
        &[(
            transparent::OutPoint::from_usize(transaction::Hash([3; 32]), 0),
            coin,
        )],
        &[(address, Amount::try_from(100_000).expect("valid amount"))],
    );

    let err = result.expect_err("dust change must be rejected");
    assert!(err.to_string().contains("dust"), "unexpected error: {err}");
}

/// A V7 transaction states the fee it pays, passes the V7 rules of `zcash_primitives`, and
/// signs its input over the ZIP 248 sighash with `SIGHASH_ALL`.
///
/// The signature is also checked here, so that a wrong sighash fails in this crate and not only
/// in the verifier tests of `zebra-consensus`.
#[test]
fn signed_transparent_v7_signs_the_zip_248_sighash() {
    use std::sync::Arc;

    use crate::transaction::HashType;

    let _init_guard = zebra_test::init();

    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            nu8: Some(1),
            ..Default::default()
        }
        .into(),
    );
    let key = TransparentSigningKey::random();
    let recipient = TransparentSigningKey::random().address(NetworkKind::Regtest);

    let outpoint = transparent::OutPoint {
        hash: transaction::Hash([1; 32]),
        index: 3,
    };
    let coin = transparent::Output {
        value: Amount::try_from(100_000_000).expect("valid amount"),
        lock_script: key.address(NetworkKind::Regtest).script(),
    };
    let send_amount = Amount::try_from(30_000_000).expect("valid amount");

    let tx = Transaction::signed_transparent_v7(
        &network,
        Height(10),
        &key,
        &[(outpoint, coin.clone())],
        &[(recipient, send_amount)],
    )
    .expect("a funded transparent spend must build");

    assert_eq!(tx.version(), 7);
    assert_eq!(tx.network_upgrade(), Some(NetworkUpgrade::Nu8));
    tx.check_v7_consensus_rules()
        .expect("the transaction follows the V7 rules that need no chain state");

    let fee = coin.value.zatoshis()
        - tx.outputs()
            .iter()
            .map(|output| output.value.zatoshis())
            .sum::<i64>();
    assert!(fee > 0);
    assert_eq!(
        tx.value_pool_deltas().fee().map(u64::from),
        u64::try_from(fee).ok(),
        "the stated fee is the value that the outputs leave",
    );

    let round_trip: Transaction = tx
        .zcash_serialize_to_vec()
        .expect("serializes")
        .zcash_deserialize_into()
        .expect("deserializes");
    assert_eq!(round_trip, tx);

    // A P2PKH unlock script pushes the signature, which ends with its hash type, and then the
    // public key.
    let inputs = tx.inputs();
    let transparent::Input::PrevOut { unlock_script, .. } = &inputs[0] else {
        panic!("the transaction spends a previous output");
    };
    let (signature_len, pushes) = unlock_script
        .as_raw_bytes()
        .split_first()
        .expect("the unlock script is not empty");
    let (signature, public_key) = pushes.split_at(usize::from(*signature_len));
    let (hash_type, signature) = signature.split_last().expect("the signature is not empty");
    assert_eq!(*hash_type, 0x01, "V7 signatures use SIGHASH_ALL");

    let sighash = tx
        .sighasher(
            NetworkUpgrade::Nu8,
            Arc::new(vec![coin.clone()]),
            Arc::new(Vec::new()),
        )
        .expect("the transaction has the NU8 branch ID and an output for its input")
        .sighash(
            HashType::ALL,
            Some((0, coin.lock_script.as_raw_bytes().to_vec())),
        );
    secp256k1::ecdsa::Signature::from_der(signature)
        .expect("the signature is DER-encoded")
        .verify(
            secp256k1::Message::from_digest(sighash.0),
            &secp256k1::PublicKey::from_slice(&public_key[1..])
                .expect("the second push is a public key"),
        )
        .expect("the input is signed over its ZIP 248 sighash");
}

/// Returns a Regtest network with NU8 active from height 1, and an amount of `zatoshis`.
fn nu8_network_and_amount() -> (Network, fn(u64) -> Amount<crate::amount::NonNegative>) {
    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            nu8: Some(1),
            ..Default::default()
        }
        .into(),
    );

    (network, |zatoshis| {
        Amount::try_from(zatoshis).expect("valid amount")
    })
}

/// `Transaction::v7_coinbase` builds V7 coinbase transactions that state what they are given,
/// pass the V7 rules of `zcash_primitives`, and have Ironwood outputs that the all-zero outgoing
/// viewing key decrypts.
///
/// The row with an Ironwood output builds a real proof.
#[test]
fn v7_coinbase_states_its_fields_and_follows_the_v7_rules() {
    use zcash_primitives::transaction::zip248::BundleType;

    use crate::{
        primitives::zcash_note_encryption::decrypts_successfully, transaction::V7Coinbase,
    };

    let _init_guard = zebra_test::init();

    let (network, amount) = nu8_network_and_amount();
    let height = Height(10);
    let miner = TransparentSigningKey::random().address(NetworkKind::Regtest);
    let stream = TransparentSigningKey::random().address(NetworkKind::Regtest);
    let shielded = ::orchard::keys::FullViewingKey::from(
        &::orchard::keys::SpendingKey::from_bytes([7; 32]).expect("valid spending key"),
    )
    .address_at(0u32, ::orchard::keys::Scope::External);

    // The payout is the subsidy, less the deposits, plus the fees, less the 60% of the fees
    // that ZIP 235 removes from circulation, rounded down.
    for (name, coinbase, payout) in [
        (
            "no deposits and no fees",
            V7Coinbase {
                height,
                block_subsidy: amount(1_000),
                transparent_outputs: vec![(miner, amount(1_000))],
                ..Default::default()
            },
            1_000,
        ),
        (
            "two deposits, miner data, fees, and two transparent outputs",
            V7Coinbase {
                height,
                block_subsidy: amount(1_000),
                lockbox_deposits: vec![(0, amount(120)), (1, amount(80))],
                miner_data: vec![1, 2, 3],
                transaction_fees: amount(9),
                transparent_outputs: vec![(miner, amount(704)), (stream, amount(100))],
                ..Default::default()
            },
            // 1,000 - 200 + 9 - 5
            804,
        ),
        (
            "no subsidy",
            V7Coinbase {
                height,
                transaction_fees: amount(10),
                transparent_outputs: vec![(miner, amount(4))],
                ..Default::default()
            },
            4,
        ),
        (
            "an Ironwood output and a transparent output",
            V7Coinbase {
                height,
                block_subsidy: amount(1_000),
                lockbox_deposits: vec![(0, amount(120))],
                transparent_outputs: vec![(stream, amount(100))],
                ironwood_outputs: vec![(shielded, amount(780))],
                ..Default::default()
            },
            880,
        ),
    ] {
        assert_eq!(coinbase.payout().expect(name), amount(payout), "{name}");

        let tx = Transaction::v7_coinbase(&network, &coinbase).expect(name);

        assert_eq!(tx.version(), 7, "{name}");
        assert_eq!(tx.network_upgrade(), Some(NetworkUpgrade::Nu8), "{name}");
        assert!(tx.is_coinbase(), "{name}");
        assert!(tx.inputs().is_empty(), "{name}");
        assert_eq!(tx.expiry_height(), Some(height), "{name}");
        assert_eq!(tx.coinbase_height(), Some(height), "{name}");
        tx.check_v7_consensus_rules().expect(name);

        let bundle = tx.coinbase_bundle().expect(name);
        assert_eq!(
            u64::from(bundle.block_subsidy()),
            u64::from(coinbase.block_subsidy),
            "{name}"
        );
        assert_eq!(
            bundle
                .lockbox_deposits()
                .iter()
                .map(|(id, value)| (id.to_u64(), amount(u64::from(*value))))
                .collect::<Vec<_>>(),
            coinbase.lockbox_deposits,
            "{name}"
        );
        assert_eq!(bundle.coinbase_data(), coinbase.miner_data, "{name}");
        assert!(bundle.miner_signals().is_none(), "{name}");
        assert_eq!(
            tx.value_pool_deltas()
                .value_delta(BundleType::FEE)
                .map_or(0, i64::from),
            coinbase.transaction_fees.zatoshis(),
            "{name}"
        );

        assert_eq!(
            tx.outputs()
                .iter()
                .map(|output| (output.lock_script.clone(), output.value))
                .collect::<Vec<_>>(),
            coinbase
                .transparent_outputs
                .iter()
                .map(|(address, value)| (address.script(), *value))
                .collect::<Vec<_>>(),
            "{name}"
        );
        assert_eq!(
            tx.ironwood_bundle()
                .map_or(0, |bundle| -i64::from(*bundle.value_balance())),
            coinbase
                .ironwood_outputs
                .iter()
                .map(|(_, value)| value.zatoshis())
                .sum::<i64>(),
            "{name}"
        );
        assert!(tx.sapling_bundle().is_none(), "{name}");
        assert!(tx.orchard_bundle().is_none(), "{name}");
        assert!(decrypts_successfully(&tx, &network, height), "{name}");

        let round_trip: Transaction = tx
            .zcash_serialize_to_vec()
            .expect("serializes")
            .zcash_deserialize_into()
            .expect("deserializes");
        assert_eq!(round_trip, tx, "{name}");
    }
}

/// `Transaction::v7_coinbase` returns the error of `zcash_primitives` for a coinbase transaction
/// that it does not build.
#[test]
fn v7_coinbase_reports_what_zcash_primitives_does_not_build() {
    use crate::transaction::V7Coinbase;

    let _init_guard = zebra_test::init();

    let (network, amount) = nu8_network_and_amount();
    let miner = TransparentSigningKey::random().address(NetworkKind::Regtest);
    let valid = V7Coinbase {
        height: Height(10),
        block_subsidy: amount(1_000),
        lockbox_deposits: vec![(0, amount(120)), (1, amount(80))],
        transparent_outputs: vec![(miner, amount(800))],
        ..Default::default()
    };
    Transaction::v7_coinbase(&network, &valid).expect("the unchanged coinbase builds");

    let bundle_fields = "outside the ranges that ZIP 248 allows";
    for (name, coinbase, expected) in [
        (
            "the outputs pay one zatoshi too much",
            V7Coinbase {
                transparent_outputs: vec![(miner, amount(801))],
                ..valid.clone()
            },
            "InsufficientFunds",
        ),
        (
            "the outputs pay one zatoshi too little",
            V7Coinbase {
                transparent_outputs: vec![(miner, amount(799))],
                ..valid.clone()
            },
            "ChangeRequired",
        ),
        (
            "no output",
            V7Coinbase {
                block_subsidy: amount(200),
                transparent_outputs: vec![],
                ..valid.clone()
            },
            "MissingOutputSideCondition",
        ),
        (
            "an unassigned lockbox identifier",
            V7Coinbase {
                lockbox_deposits: vec![(0, amount(120)), (2, amount(80))],
                ..valid.clone()
            },
            "UnregisteredLockboxId",
        ),
        (
            "lockbox deposits in descending order",
            V7Coinbase {
                lockbox_deposits: vec![(1, amount(80)), (0, amount(120))],
                ..valid.clone()
            },
            bundle_fields,
        ),
        (
            "a zero lockbox deposit",
            V7Coinbase {
                lockbox_deposits: vec![(0, amount(200)), (1, amount(0))],
                ..valid.clone()
            },
            bundle_fields,
        ),
        (
            "lockbox deposits above the subsidy",
            V7Coinbase {
                block_subsidy: amount(199),
                ..valid.clone()
            },
            bundle_fields,
        ),
        (
            "a zero height",
            V7Coinbase {
                height: Height(0),
                ..valid.clone()
            },
            bundle_fields,
        ),
        (
            "95 bytes of miner data",
            V7Coinbase {
                miner_data: vec![0; 95],
                ..valid.clone()
            },
            bundle_fields,
        ),
        (
            "a height before NU8",
            V7Coinbase {
                height: Height(10),
                ..valid.clone()
            },
            "TargetIncompatible",
        ),
    ] {
        // Only the last row needs a network where NU8 is not active at the coinbase's height.
        let network = if expected == "TargetIncompatible" {
            Network::new_regtest(Default::default())
        } else {
            network.clone()
        };
        let error = Transaction::v7_coinbase(&network, &coinbase)
            .expect_err(name)
            .to_string();

        assert!(
            error.contains(expected),
            "{name}: unexpected error: {error}"
        );
    }
}

/// The signature hasher refuses a PQ coin paired with an outpoint that its PQ input doesn't
/// name, or a list with too few coins, so a caller that loads coins in the wrong order gets an
/// error instead of a wrong signature hash.
#[test]
fn the_sighasher_refuses_pq_coins_for_other_outpoints() {
    use crate::transaction::LockTime;

    let _init_guard = zebra_test::init();

    let lock = transparent::PqLock {
        format: transparent::PqFormat::ZERO,
        scheme: transparent::PqScheme::BONSAI,
        commitment: [3; transparent::PQ_COMMITMENT_LEN],
    };
    let coin = transparent::PqOutput::new(Amount::try_from(10_000).expect("valid amount"), lock);
    let outpoint = |index| transparent::OutPoint {
        hash: transaction::Hash([1; 32]),
        index,
    };
    let pq_input = |index| transparent::PqInput {
        outpoint: outpoint(index),
        sequence: u32::MAX,
        unlock_script: transparent::Script::new(&[]),
    };
    let tx = Transaction::test_v7(
        Vec::new(),
        Vec::new(),
        vec![pq_input(0), pq_input(1)],
        Vec::new(),
        LockTime::unlocked(),
        Height(10),
    );
    let sighasher = |coins: Vec<(transparent::OutPoint, transparent::PqOutput)>| {
        tx.sighasher(
            NetworkUpgrade::Nu8,
            std::sync::Arc::new(Vec::new()),
            std::sync::Arc::new(coins),
        )
    };

    assert!(sighasher(vec![(outpoint(0), coin), (outpoint(1), coin)]).is_ok());
    assert!(sighasher(vec![(outpoint(1), coin), (outpoint(0), coin)]).is_err());
    assert!(sighasher(vec![(outpoint(0), coin), (outpoint(2), coin)]).is_err());
    assert!(sighasher(vec![(outpoint(0), coin)]).is_err());
}

/// A [`transaction::PqSigningKey`] owns coins locked to the format 0 commitment to its single-key
/// body, and signs the message of a PQ input with a Bonsai signature, which has no hash type byte.
/// Its unlock scripts use the shortest pushes.
#[test]
fn a_pq_signing_key_signs_the_message_of_a_pq_input() {
    use crate::transaction::{
        test_signing_pq::{minimal_push, pq_unlock_script},
        LockTime, PqSigningKey,
    };

    let _init_guard = zebra_test::init();

    let key = PqSigningKey::from_seed(&[0x11; PqSigningKey::SEED_BYTES]);
    let public_key = key.public_key();
    assert_eq!(key.body(), [&[40][..], &public_key, &[0xba]].concat());
    assert_eq!(
        key.lock().commitment,
        transparent::pq_commitment(&key.body())
    );

    let coin =
        transparent::PqOutput::new(Amount::try_from(10_000).expect("valid amount"), key.lock());
    let tx = Transaction::test_v7(
        Vec::new(),
        Vec::new(),
        vec![transparent::PqInput {
            outpoint: transparent::OutPoint {
                hash: transaction::Hash([1; 32]),
                index: 0,
            },
            sequence: u32::MAX,
            unlock_script: transparent::Script::new(&[]),
        }],
        Vec::new(),
        LockTime::unlocked(),
        Height(10),
    );
    let sighasher = tx
        .sighasher(
            NetworkUpgrade::Nu8,
            std::sync::Arc::new(Vec::new()),
            std::sync::Arc::new(tx.pq_spent_outpoints().zip([coin]).collect()),
        )
        .expect("the transaction has the NU8 branch ID and its PQ coin");
    let signature = key.sign_pq_input(&sighasher, 0);
    assert_eq!(
        signature.len(),
        zpq_blake2_160::SIGNATURE_BYTES,
        "a PQ signature has no hash type byte"
    );
    let signature = &signature[..];

    // The signature signs the input's sighash with the context `ZcashT`, on every network.
    let sighash = sighasher
        .v7_pq_input_sighash(0)
        .expect("the transaction has a PQ input");
    assert!(zpq_blake2_160::verify(
        &public_key,
        &sighash.0,
        b"ZcashT",
        signature
    ));
    assert!(!zpq_blake2_160::verify(
        &public_key,
        &sighash.0,
        b"ZcashS",
        signature
    ));

    for (data, push) in [
        (&[][..], vec![0x00]),
        (&[0x01], vec![0x51]),
        (&[0x10], vec![0x60]),
        (&[0x81], vec![0x4f]),
        (&[0x11], vec![0x01, 0x11]),
        (&[0x00], vec![0x01, 0x00]),
    ] {
        assert_eq!(minimal_push(data), push, "{data:02x?}");
    }
    for (len, prefix) in [
        (75, vec![75]),
        (76, vec![0x4c, 76]),
        (256, vec![0x4d, 0x00, 0x01]),
    ] {
        assert_eq!(minimal_push(&vec![7; len])[..prefix.len()], prefix[..]);
    }
    assert_eq!(
        pq_unlock_script(&[&[], &[0x02]], &[0x51, 0x52]).as_raw_bytes(),
        [0x00, 0x52, 0x02, 0x51, 0x52]
    );
}
