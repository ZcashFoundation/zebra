//! Tests for [`Transaction::signed_transparent`], `Transaction::signed_transparent_v7` and the
//! post-quantum (PQ) signing helpers.
//!
//! Signature validity is not checked here before V7: the regtest integration test in `zebrad`
//! sends those transactions through consensus verification, which is the only oracle that
//! counts. No verifier accepts a V7 transaction yet, so the V7 test checks the signature itself.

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
/// The signature is checked here because no verifier accepts a V7 transaction yet.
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

/// A [`transaction::PqSigningKey`] owns coins locked to the SHA-256 hash of its single-key body,
/// and signs the message of a PQ input with a Bonsai signature and the `SIGHASH_ALL` byte. Its
/// unlock scripts use the shortest pushes.
#[test]
fn a_pq_signing_key_signs_the_message_of_a_pq_input() {
    use sha2::{Digest as _, Sha256};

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
        <[u8; 32]>::from(Sha256::digest(key.body()))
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
            std::sync::Arc::new(vec![coin]),
        )
        .expect("the transaction has the NU8 branch ID and its PQ coin");
    let signature = key.sign_pq_input(&sighasher, NetworkKind::Regtest, 0);
    let (hash_type, signature) = signature.split_last().expect("a signature");
    assert_eq!(*hash_type, 0x01, "PQ signatures use SIGHASH_ALL");

    let message = |network| {
        sighasher
            .pq_signed_message(network, 0)
            .expect("the transaction has a PQ input")
    };
    assert!(zpq_blake2_160::verify(
        &public_key,
        &message(NetworkKind::Regtest),
        signature
    ));
    assert!(!zpq_blake2_160::verify(
        &public_key,
        &message(NetworkKind::Mainnet),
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
