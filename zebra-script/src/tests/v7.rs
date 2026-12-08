//! Tests for the `SIGHASH_ALL` rule of V7 transaction inputs ([ZIP 248]).
//!
//! Every signature is a real secp256k1 signature over the sighash that Zebra computes for the
//! input, so a spend only fails for the reason that its case names.
//!
//! [ZIP 248]: https://zips.z.cash/zip-0248#consensus-rules

use std::sync::Arc;

use secp256k1::{Message, SecretKey};
use zcash_primitives::transaction::{Authorized, TransactionData, TxVersion};
use zcash_protocol::{consensus::BranchId, value::Zatoshis};
use zcash_script::script;
use zcash_transparent::{
    address::Script,
    bundle::{self, OutPoint, TxIn, TxOut},
};
use zebra_chain::{
    amount::Amount,
    block::Height,
    parameters::{testnet::ConfiguredActivationHeights, Network, NetworkKind, NetworkUpgrade},
    serialization::ZcashDeserializeInto,
    transaction::{self, HashType, SigHasher, Transaction, TransparentSigningKey},
    transparent,
};

use crate::{CachedFfiTransaction, Error};

const OP_0: u8 = 0x00;
const OP_1: u8 = 0x51;
const OP_2: u8 = 0x52;
const OP_DUP: u8 = 0x76;
const OP_EQUAL: u8 = 0x87;
const OP_EQUALVERIFY: u8 = 0x88;
const OP_NOT: u8 = 0x91;
const OP_HASH160: u8 = 0xa9;
const OP_CHECKSIG: u8 = 0xac;
const OP_CHECKMULTISIG: u8 = 0xae;

/// The value of the output that a [`spend`] spends.
const SPENT_VALUE: u64 = 10_000;

/// The value of the output that a [`spend`] creates.
const OUTPUT_VALUE: u64 = 1;

/// Returns the network upgrade that a [`spend`] of `version` is made for.
fn network_upgrade(version: TxVersion) -> NetworkUpgrade {
    if version == TxVersion::V7 {
        NetworkUpgrade::Nu8
    } else {
        NetworkUpgrade::Nu5
    }
}

/// Returns a V5 or V7 transaction with one input, which has `unlock_script`, and one output.
fn spend(version: TxVersion, unlock_script: &[u8]) -> Transaction {
    let bundle = bundle::Bundle {
        vin: vec![TxIn::from_parts(
            OutPoint::new([0; 32], 0),
            Script(script::Code(unlock_script.to_vec())),
            u32::MAX,
        )],
        vout: vec![TxOut::new(
            Zatoshis::const_from_u64(OUTPUT_VALUE),
            Script(script::Code(vec![OP_0])),
        )],
        pq_vin: Vec::new(),
        pq_vout: Vec::new(),
        authorization: bundle::Authorized,
    };

    let data: TransactionData<Authorized> = if version == TxVersion::V7 {
        // A V7 transaction states the value that leaves the transparent pool, which is its fee.
        let fee = Zatoshis::const_from_u64(SPENT_VALUE - OUTPUT_VALUE);
        let data = TransactionData::from_parts_v7_balanced(
            BranchId::Nu8,
            0,
            10.into(),
            fee.into(),
            |_| Some(Zatoshis::const_from_u64(SPENT_VALUE)),
            Zatoshis::ZERO,
            Some(bundle),
            None,
            None,
            None,
        )
        .expect("the fee is a valid amount");
        data.check_v7_consensus_rules()
            .expect("the transaction follows the V7 rules that need no chain state");

        data
    } else {
        assert_eq!(version, TxVersion::V5);
        TransactionData::from_parts(
            version,
            BranchId::Nu5,
            0,
            10.into(),
            Some(bundle),
            None,
            None,
            None,
        )
        .expect("not a v7 transaction")
    };

    let mut bytes = Vec::new();
    data.freeze()
        .expect("the transaction has a valid format")
        .write(&mut bytes)
        .expect("writing to a vector does not fail");

    bytes
        .zcash_deserialize_into()
        .expect("Zebra reads a transaction that zcash_primitives wrote")
}

/// Returns the output that a [`spend`] spends, locked by `lock_script`.
fn previous_outputs(lock_script: &[u8]) -> Arc<Vec<transparent::Output>> {
    Arc::new(vec![transparent::Output {
        value: SPENT_VALUE.try_into().expect("a small valid amount"),
        lock_script: transparent::Script::new(lock_script),
    }])
}

/// Returns the sighash that a signature with `hash_type` signs in a [`spend`] of `version` of
/// an output locked by `lock_script`.
///
/// `script_code` is the script that checks the signature: `lock_script`, or the redeem script
/// of a P2SH output.
fn sighash(
    version: TxVersion,
    lock_script: &[u8],
    script_code: &[u8],
    hash_type: HashType,
) -> [u8; 32] {
    // V5 and V7 sighashes do not depend on the unlock scripts, so the transaction can be
    // signed before it has them.
    SigHasher::new(
        &spend(version, &[]),
        network_upgrade(version),
        previous_outputs(lock_script),
        Arc::new(Vec::new()),
    )
    .expect("the transaction has the branch ID of its network upgrade and one spent output")
    .sighash(hash_type, Some((0, script_code.to_vec())))
    .0
}

/// Returns a push of the signature of `sighash` by `key`, with `hash_type` as its last byte.
fn signature(key: &SecretKey, sighash: [u8; 32], hash_type: u8) -> Vec<u8> {
    let signature = secp256k1::ecdsa::sign(Message::from_digest(sighash), key).serialize_der();

    let mut push = vec![u8::try_from(signature.len() + 1)
        .expect("a DER signature and its hash type fit in a direct push")];
    push.extend_from_slice(&signature);
    push.push(hash_type);
    push
}

/// Returns a direct push of `data`, which must be at most 75 bytes long.
fn push(data: &[u8]) -> Vec<u8> {
    let len = u8::try_from(data.len()).expect("the data fits in a direct push");
    assert!(len <= 75);

    [&[len][..], data].concat()
}

/// Returns a secret key made of `byte`, and its compressed public key.
fn key_pair(byte: u8) -> (SecretKey, [u8; 33]) {
    let key = SecretKey::from_secret_bytes([byte; 32]).expect("a valid secret key");
    let public_key = secp256k1::PublicKey::from_secret_key(&key).serialize();

    (key, public_key)
}

/// Returns the hash that P2PKH and P2SH lock scripts commit to.
fn hash160(data: &[u8]) -> [u8; 20] {
    use ripemd::{Digest as _, Ripemd160};
    use sha2::Sha256;

    Ripemd160::digest(Sha256::digest(data)).into()
}

/// Verifies the input of a [`spend`] of `version` with `unlock_script`, which spends an output
/// locked by `lock_script`.
fn is_valid(version: TxVersion, unlock_script: &[u8], lock_script: &[u8]) -> Result<(), Error> {
    CachedFfiTransaction::new_legacy(
        Arc::new(spend(version, unlock_script)),
        previous_outputs(lock_script),
        network_upgrade(version),
    )
    .expect("the transaction has the branch ID of its network upgrade and one spent output")
    .is_valid(0)
}

/// Checks that Zebra accepts the inputs of a V7 transaction that `zcash_primitives` built and
/// signed, so both compute the same ZIP 248 sighash for each input.
#[test]
fn v7_inputs_signed_by_zcash_primitives_are_valid() {
    let _init_guard = zebra_test::init();

    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            nu8: Some(1),
            ..Default::default()
        }
        .into(),
    );
    let key = TransparentSigningKey::random();

    // Each input spends another amount, so its sighash is only valid at its own position.
    let coins: Vec<_> = [100_000_000, 50_000_000]
        .into_iter()
        .zip(0..)
        .map(|(value, index)| {
            let outpoint = transparent::OutPoint {
                hash: transaction::Hash([1; 32]),
                index,
            };
            let output = transparent::Output {
                value: Amount::try_from(value).expect("a valid amount"),
                lock_script: key.address(NetworkKind::Regtest).script(),
            };
            (outpoint, output)
        })
        .collect();
    let tx = Transaction::signed_transparent_v7(&network, Height(10), &key, &coins, &[])
        .expect("the spent outputs pay the fee");
    assert_eq!(tx.version(), 7);

    let tx = Arc::new(tx);
    let mut spent_outputs: Vec<_> = coins.into_iter().map(|(_, output)| output).collect();
    let is_valid = |spent_outputs: &[transparent::Output], input_index| {
        CachedFfiTransaction::new_legacy(
            tx.clone(),
            Arc::new(spent_outputs.to_vec()),
            NetworkUpgrade::Nu8,
        )
        .expect("the transaction has the NU8 branch ID and an output for each input")
        .is_valid(input_index)
    };

    for input_index in 0..2 {
        assert_eq!(is_valid(&spent_outputs, input_index), Ok(()));
    }

    // The signatures do not verify against the amount of the other input.
    spent_outputs.reverse();
    for input_index in 0..2 {
        assert_eq!(
            is_valid(&spent_outputs, input_index),
            Err(Error::ScriptInvalid)
        );
    }
}

/// Checks that a V7 input is only valid with a `SIGHASH_ALL` signature, and that a V5 input
/// keeps every hash type it had, for a P2PKH output and a P2SH one.
///
/// Each V5 signature is valid for the sighash of its hash type. V7 only has a sighash for
/// `SIGHASH_ALL`, so each V7 signature is valid for that one, whatever its hash type byte is.
#[test]
fn v7_signature_must_be_sighash_all() {
    let _init_guard = zebra_test::init();

    let (key, public_key) = key_pair(0xcd);

    let p2pkh_lock_script = [
        &[OP_DUP, OP_HASH160][..],
        &push(&hash160(&public_key)),
        &[OP_EQUALVERIFY, OP_CHECKSIG],
    ]
    .concat();
    let redeem_script = [&push(&public_key)[..], &[OP_CHECKSIG]].concat();
    let p2sh_lock_script = [
        &[OP_HASH160][..],
        &push(&hash160(&redeem_script)),
        &[OP_EQUAL],
    ]
    .concat();

    // The name of the spent output, its lock script, the script that checks the signature, and
    // what the unlock script pushes after the signature.
    let scripts = [
        (
            "P2PKH",
            &p2pkh_lock_script,
            &p2pkh_lock_script,
            push(&public_key),
        ),
        (
            "P2SH",
            &p2sh_lock_script,
            &redeem_script,
            push(&redeem_script),
        ),
    ];

    // The hash type byte of the signature, the hash type that it is signed for, and the result
    // for a V5 and for a V7 input.
    let not_all = Err(Error::SighashTypeNotAll);
    let hash_types = [
        (0x01, HashType::ALL, Ok(()), Ok(())),
        (0x02, HashType::NONE, Ok(()), not_all.clone()),
        (0x03, HashType::SINGLE, Ok(()), not_all.clone()),
        (0x81, HashType::ALL_ANYONECANPAY, Ok(()), not_all.clone()),
        (0x82, HashType::NONE_ANYONECANPAY, Ok(()), not_all.clone()),
        (0x83, HashType::SINGLE_ANYONECANPAY, Ok(()), not_all.clone()),
        // Undefined hash types, which V4 treats as `SIGHASH_ALL` and V5 never accepts.
        (
            0x41,
            HashType::ALL,
            Err(Error::ScriptInvalid),
            not_all.clone(),
        ),
        (0x00, HashType::ALL, Err(Error::ScriptInvalid), not_all),
    ];

    for (script_name, lock_script, script_code, after_signature) in scripts {
        for (hash_type_byte, hash_type, v5_result, v7_result) in hash_types.clone() {
            for (version, expected) in [(TxVersion::V5, v5_result), (TxVersion::V7, v7_result)] {
                let signed_hash_type = match version {
                    TxVersion::V7 => HashType::ALL,
                    _ => hash_type,
                };
                let sighash = sighash(version, lock_script, script_code, signed_hash_type);
                let unlock_script = [
                    signature(&key, sighash, hash_type_byte),
                    after_signature.clone(),
                ]
                .concat();

                assert_eq!(
                    is_valid(version, &unlock_script, lock_script),
                    expected,
                    "{script_name} spend in a {version:?} transaction, signed with hash type \
                     {hash_type_byte:#04x}"
                );
            }
        }
    }
}

/// Checks that a V7 input is invalid when its script turns the failed check of a signature
/// with another hash type into a success, where a V5 input is valid.
///
/// The lock script is `<public key> OP_CHECKSIG OP_NOT`, so the script succeeds exactly when
/// the signature check fails. A script can't undo the `SIGHASH_ALL` rule this way, but it can
/// still negate the failed check of a `SIGHASH_ALL` signature, or of an empty one.
#[test]
fn v7_script_cannot_negate_the_sighash_all_rule() {
    let _init_guard = zebra_test::init();

    let (key, public_key) = key_pair(0xcd);
    let (other_key, _) = key_pair(0xab);

    let lock_script = [&push(&public_key)[..], &[OP_CHECKSIG, OP_NOT]].concat();

    // A signature of the `SIGHASH_ALL` sighash, with any hash type byte.
    let sign_all = |version, key, hash_type_byte| {
        let sighash = sighash(version, &lock_script, &lock_script, HashType::ALL);
        signature(key, sighash, hash_type_byte)
    };

    let cases = [
        (
            "the hash type fails the V7 input, whatever the script does with the check",
            TxVersion::V7,
            sign_all(TxVersion::V7, &key, 0x02),
            Err(Error::SighashTypeNotAll),
        ),
        (
            "the V5 check fails because the signature is for another hash type, and the script \
             negates it",
            TxVersion::V5,
            sign_all(TxVersion::V5, &key, 0x02),
            Ok(()),
        ),
        (
            "the hash type fails the V7 input even if the signature is by another key",
            TxVersion::V7,
            sign_all(TxVersion::V7, &other_key, 0x02),
            Err(Error::SighashTypeNotAll),
        ),
        (
            "the V7 SIGHASH_ALL signature passes its check, so OP_NOT leaves a false value",
            TxVersion::V7,
            sign_all(TxVersion::V7, &key, 0x01),
            Err(Error::ScriptInvalid),
        ),
        (
            "the V7 SIGHASH_ALL signature by another key fails its check, and the script \
             negates it",
            TxVersion::V7,
            sign_all(TxVersion::V7, &other_key, 0x01),
            Ok(()),
        ),
        (
            "the rule does not apply to an empty V7 signature",
            TxVersion::V7,
            vec![OP_0],
            Ok(()),
        ),
        (
            "an empty V5 signature fails its check, and the script negates it",
            TxVersion::V5,
            vec![OP_0],
            Ok(()),
        ),
    ];

    for (name, version, unlock_script, expected) in cases {
        assert_eq!(
            is_valid(version, &unlock_script, &lock_script),
            expected,
            "{name}"
        );
    }
}

/// Checks the `SIGHASH_ALL` rule on the signatures of a V7 1-of-2 multisig input.
#[test]
fn v7_multisig_signature_must_be_sighash_all() {
    let _init_guard = zebra_test::init();

    let (first_key, first_public_key) = key_pair(0xcd);
    let (second_key, second_public_key) = key_pair(0xab);

    let lock_script = [
        &[OP_1][..],
        &push(&first_public_key),
        &push(&second_public_key),
        &[OP_2, OP_CHECKMULTISIG],
    ]
    .concat();

    let sighash = sighash(TxVersion::V7, &lock_script, &lock_script, HashType::ALL);
    // `OP_CHECKMULTISIG` pops one more value than its signatures.
    let cases = [
        (
            "SIGHASH_ALL by the first key",
            signature(&first_key, sighash, 0x01),
            Ok(()),
        ),
        (
            "SIGHASH_ALL by the second key",
            signature(&second_key, sighash, 0x01),
            Ok(()),
        ),
        (
            "SIGHASH_NONE by the first key",
            signature(&first_key, sighash, 0x02),
            Err(Error::SighashTypeNotAll),
        ),
        (
            "SIGHASH_SINGLE|SIGHASH_ANYONECANPAY by the second key",
            signature(&second_key, sighash, 0x83),
            Err(Error::SighashTypeNotAll),
        ),
        ("empty signature", vec![OP_0], Err(Error::ScriptInvalid)),
    ];

    for (name, signature, expected) in cases {
        assert_eq!(
            is_valid(
                TxVersion::V7,
                &[&[OP_0][..], &signature].concat(),
                &lock_script
            ),
            expected,
            "{name}"
        );
    }
}

/// Checks that the `SIGHASH_ALL` rule covers a signature that `OP_CHECKMULTISIG` never checks.
///
/// The lock script is a 2-of-2 multisig followed by `OP_NOT`, and both signatures are by the
/// first key. The check of the last signature fails, and then `OP_CHECKMULTISIG` stops, because
/// one key is left for two signatures.
#[test]
fn v7_sighash_all_rule_covers_signatures_that_multisig_does_not_check() {
    let _init_guard = zebra_test::init();

    let (first_key, first_public_key) = key_pair(0xcd);
    let (_, second_public_key) = key_pair(0xab);

    let lock_script = [
        &[OP_2][..],
        &push(&first_public_key),
        &push(&second_public_key),
        &[OP_2, OP_CHECKMULTISIG, OP_NOT],
    ]
    .concat();

    let sighash = sighash(TxVersion::V7, &lock_script, &lock_script, HashType::ALL);
    let all = signature(&first_key, sighash, 0x01);
    let none = signature(&first_key, sighash, 0x02);

    assert_eq!(
        is_valid(
            TxVersion::V7,
            &[&[OP_0][..], &none, &all].concat(),
            &lock_script
        ),
        Err(Error::SighashTypeNotAll),
        "the SIGHASH_NONE signature is never checked"
    );
    assert_eq!(
        is_valid(
            TxVersion::V7,
            &[&[OP_0][..], &all, &all].concat(),
            &lock_script
        ),
        Ok(()),
        "both signatures are SIGHASH_ALL"
    );
    assert_eq!(
        is_valid(
            TxVersion::V7,
            &[&[OP_0][..], &all, &none].concat(),
            &lock_script
        ),
        Err(Error::SighashTypeNotAll),
        "the SIGHASH_NONE signature is checked first"
    );
}
