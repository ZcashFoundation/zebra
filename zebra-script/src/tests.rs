#![allow(clippy::unwrap_in_result)]

use hex::FromHex;
use std::sync::Arc;
use zebra_chain::{
    block::{self, Height},
    parameters::{Network, NetworkUpgrade},
    serialization::{ZcashDeserialize, ZcashDeserializeInto},
    transaction::{self, HashType, LockTime, SigHasher, Transaction},
    transparent::{self, Output},
};
use zebra_test::prelude::*;

use crate::{legacy_sigop_count, p2sh_sigop_count, Sigops};

lazy_static::lazy_static! {
    pub static ref SCRIPT_PUBKEY: Vec<u8> = <Vec<u8>>::from_hex("76a914f47cac1e6fec195c055994e8064ffccce0044dd788ac")
        .unwrap();
    pub static ref SCRIPT_TX: Vec<u8> = <Vec<u8>>::from_hex("0400008085202f8901fcaf44919d4a17f6181a02a7ebe0420be6f7dad1ef86755b81d5a9567456653c010000006a473044022035224ed7276e61affd53315eca059c92876bc2df61d84277cafd7af61d4dbf4002203ed72ea497a9f6b38eb29df08e830d99e32377edb8a574b8a289024f0241d7c40121031f54b095eae066d96b2557c1f99e40e967978a5fd117465dbec0986ca74201a6feffffff020050d6dc0100000017a9141b8a9bda4b62cd0d0582b55455d0778c86f8628f870d03c812030000001976a914e4ff5512ffafe9287992a1cd177ca6e408e0300388ac62070d0095070d000000000000000000000000")
        .expect("Block bytes are in valid hex representation");
}

fn verify_valid_script(nu: NetworkUpgrade, tx: &[u8], amount: u64, pubkey: &[u8]) -> Result<()> {
    let transaction = tx.zcash_deserialize_into::<Arc<zebra_chain::transaction::Transaction>>()?;
    let output = transparent::Output {
        value: amount.try_into()?,
        lock_script: transparent::Script::new(pubkey),
    };
    let input_index = 0;

    let previous_output = Arc::new(vec![output]);
    let verifier = super::CachedFfiTransaction::new(transaction, previous_output, nu)
        .expect("network upgrade should be valid for tx");
    verifier.is_valid(input_index)?;

    Ok(())
}

#[test]
fn verify_valid_script_v4() -> Result<()> {
    let _init_guard = zebra_test::init();

    verify_valid_script(
        NetworkUpgrade::Blossom,
        &SCRIPT_TX,
        212 * u64::pow(10, 8),
        &SCRIPT_PUBKEY,
    )
}

#[test]
fn count_legacy_sigops() -> Result<()> {
    let _init_guard = zebra_test::init();

    let tx = SCRIPT_TX.zcash_deserialize_into::<Arc<zebra_chain::transaction::Transaction>>()?;

    assert_eq!(tx.sigops(), 1);

    Ok(())
}

#[test]
fn fail_invalid_script() -> Result<()> {
    let _init_guard = zebra_test::init();

    let transaction =
        SCRIPT_TX.zcash_deserialize_into::<Arc<zebra_chain::transaction::Transaction>>()?;
    let coin = u64::pow(10, 8);
    let amount = 211 * coin;
    let output = transparent::Output {
        value: amount.try_into()?,
        lock_script: transparent::Script::new(&SCRIPT_PUBKEY.clone()[..]),
    };
    let input_index = 0;
    let verifier = super::CachedFfiTransaction::new(
        transaction,
        Arc::new(vec![output]),
        NetworkUpgrade::Blossom,
    )
    .expect("network upgrade should be valid for tx");
    verifier
        .is_valid(input_index)
        .expect_err("verification should fail");

    Ok(())
}

#[test]
fn reuse_script_verifier_pass_pass() -> Result<()> {
    let _init_guard = zebra_test::init();

    let coin = u64::pow(10, 8);
    let transaction =
        SCRIPT_TX.zcash_deserialize_into::<Arc<zebra_chain::transaction::Transaction>>()?;
    let amount = 212 * coin;
    let output = transparent::Output {
        value: amount.try_into()?,
        lock_script: transparent::Script::new(&SCRIPT_PUBKEY.clone()),
    };

    let verifier = super::CachedFfiTransaction::new(
        transaction,
        Arc::new(vec![output]),
        NetworkUpgrade::Blossom,
    )
    .expect("network upgrade should be valid for tx");

    let input_index = 0;

    verifier.is_valid(input_index)?;
    verifier.is_valid(input_index)?;

    Ok(())
}

#[test]
fn reuse_script_verifier_pass_fail() -> Result<()> {
    let _init_guard = zebra_test::init();

    let coin = u64::pow(10, 8);
    let amount = 212 * coin;
    let output = transparent::Output {
        value: amount.try_into()?,
        lock_script: transparent::Script::new(&SCRIPT_PUBKEY.clone()),
    };
    let transaction =
        SCRIPT_TX.zcash_deserialize_into::<Arc<zebra_chain::transaction::Transaction>>()?;

    let verifier = super::CachedFfiTransaction::new(
        transaction,
        Arc::new(vec![output]),
        NetworkUpgrade::Blossom,
    )
    .expect("network upgrade should be valid for tx");

    let input_index = 0;

    verifier.is_valid(input_index)?;
    verifier
        .is_valid(input_index + 1)
        .expect_err("verification should fail");

    Ok(())
}

#[test]
fn reuse_script_verifier_fail_pass() -> Result<()> {
    let _init_guard = zebra_test::init();

    let coin = u64::pow(10, 8);
    let amount = 212 * coin;
    let output = transparent::Output {
        value: amount.try_into()?,
        lock_script: transparent::Script::new(&SCRIPT_PUBKEY.clone()),
    };
    let transaction =
        SCRIPT_TX.zcash_deserialize_into::<Arc<zebra_chain::transaction::Transaction>>()?;

    let verifier = super::CachedFfiTransaction::new(
        transaction,
        Arc::new(vec![output]),
        NetworkUpgrade::Blossom,
    )
    .expect("network upgrade should be valid for tx");

    let input_index = 0;

    verifier
        .is_valid(input_index + 1)
        .expect_err("verification should fail");
    verifier.is_valid(input_index)?;

    Ok(())
}

#[test]
fn reuse_script_verifier_fail_fail() -> Result<()> {
    let _init_guard = zebra_test::init();

    let coin = u64::pow(10, 8);
    let amount = 212 * coin;
    let output = transparent::Output {
        value: amount.try_into()?,
        lock_script: transparent::Script::new(&SCRIPT_PUBKEY.clone()),
    };
    let transaction =
        SCRIPT_TX.zcash_deserialize_into::<Arc<zebra_chain::transaction::Transaction>>()?;

    let verifier = super::CachedFfiTransaction::new(
        transaction,
        Arc::new(vec![output]),
        NetworkUpgrade::Blossom,
    )
    .expect("network upgrade should be valid for tx");

    let input_index = 0;

    verifier
        .is_valid(input_index + 1)
        .expect_err("verification should fail");

    verifier
        .is_valid(input_index + 1)
        .expect_err("verification should fail");

    Ok(())
}

#[test]
fn p2sh() -> Result<()> {
    let _init_guard = zebra_test::init();

    // real tx with txid 51ded0b026f1ff56639447760bcd673b9f4e44a8afbf3af1dbaa6ca1fd241bea
    let serialized_tx = "0400008085202f8901c21354bf2305e474ad695382e68efc06e2f8b83c512496f615d153c2e00e688b00000000fdfd0000483045022100d2ab3e6258fe244fa442cfb38f6cef9ac9a18c54e70b2f508e83fa87e20d040502200eead947521de943831d07a350e45af8e36c2166984a8636f0a8811ff03ed09401473044022013e15d865010c257eef133064ef69a780b4bc7ebe6eda367504e806614f940c3022062fdbc8c2d049f91db2042d6c9771de6f1ef0b3b1fea76c1ab5542e44ed29ed8014c69522103b2cc71d23eb30020a4893982a1e2d352da0d20ee657fa02901c432758909ed8f21029d1e9a9354c0d2aee9ffd0f0cea6c39bbf98c4066cf143115ba2279d0ba7dabe2103e32096b63fd57f3308149d238dcbb24d8d28aad95c0e4e74e3e5e6a11b61bcc453aeffffffff0250954903000000001976a914a5a4e1797dac40e8ce66045d1a44c4a63d12142988acccf41c590000000017a9141c973c68b2acc6d6688eff9c7a9dd122ac1346ab8786c72400000000000000000000000000000000";
    let serialized_output = "4065675c0000000017a914c117756dcbe144a12a7c33a77cfa81aa5aeeb38187";
    let tx =
        Transaction::zcash_deserialize(&hex::decode(serialized_tx).unwrap().to_vec()[..]).unwrap();

    let previous_output =
        Output::zcash_deserialize(&hex::decode(serialized_output).unwrap().to_vec()[..]).unwrap();

    let verifier = super::CachedFfiTransaction::new(
        Arc::new(tx),
        Arc::new(vec![previous_output]),
        NetworkUpgrade::Nu5,
    )
    .expect("network upgrade should be valid for tx");

    verifier.is_valid(0)?;

    Ok(())
}

/// Construct a V5 P2PKH transaction with a given sighash type byte in the signature,
/// then verify it through the full script verification path (CachedFfiTransaction::is_valid).
///
/// This reproduces the regtest experiments from docs/analysis/sighash_consensus_divergence_report.md:
/// - canonical_hash_type: the HashType used to compute the sighash for signing (must be valid)
/// - sig_hash_type_byte: the raw byte appended to the DER signature in the unlock script
///
/// When sig_hash_type_byte differs from the canonical byte but canonicalizes to the same
/// HashType via from_bits(byte, false), Zebra accepts the transaction. zcashd rejects it
/// for v5 transactions because SighashType::parse rejects undefined raw values.
fn build_and_verify_v5_p2pkh(
    canonical_hash_type: HashType,
    sig_hash_type_byte: u8,
) -> std::result::Result<(), crate::Error> {
    use ripemd::{Digest as _, Ripemd160};
    use secp256k1::{Message, SecretKey};
    use sha2::Sha256;

    // Deterministic keypair (32 bytes, nonzero)
    let secret_key = SecretKey::from_secret_bytes([0xcd; 32]).expect("valid secret key");
    let public_key = secp256k1::PublicKey::from_secret_key(&secret_key);
    let pubkey_bytes = public_key.serialize(); // 33 bytes, compressed

    // Derive P2PKH lock script: OP_DUP OP_HASH160 <20-byte-hash> OP_EQUALVERIFY OP_CHECKSIG
    let sha_hash = Sha256::digest(pubkey_bytes);
    let pub_key_hash: [u8; 20] = Ripemd160::digest(sha_hash).into();
    let mut lock_script_bytes = vec![
        0x76, // OP_DUP
        0xa9, // OP_HASH160
        0x14, // Push 20 bytes
    ];
    lock_script_bytes.extend_from_slice(&pub_key_hash);
    lock_script_bytes.push(0x88); // OP_EQUALVERIFY
    lock_script_bytes.push(0xac); // OP_CHECKSIG
    let lock_script = transparent::Script::new(&lock_script_bytes);

    let previous_output = transparent::Output {
        value: 1_0000_0000u64.try_into().expect("valid amount"),
        lock_script: lock_script.clone(),
    };

    // Build a V5 transaction with a placeholder unlock script.
    // For v5/ZIP-244, the sighash does NOT depend on the unlock script contents,
    // so we can compute the sighash with a placeholder, sign, then rebuild.
    let placeholder_tx = Transaction::test_v5(
        NetworkUpgrade::Nu5,
        vec![transparent::Input::PrevOut {
            outpoint: transparent::OutPoint {
                hash: transaction::Hash([0u8; 32]),
                index: 0,
            },
            unlock_script: transparent::Script::new(&[]),
            sequence: u32::MAX,
        }],
        vec![transparent::Output {
            value: 9000_0000u64.try_into().expect("valid amount"),
            lock_script: transparent::Script::new(&[0x00]), // OP_FALSE (burn)
        }],
        LockTime::unlocked(),
        block::Height(0),
    );

    // Compute the sighash for the canonical hash type
    let all_previous_outputs = Arc::new(vec![previous_output.clone()]);
    let sighasher = SigHasher::new(&placeholder_tx, NetworkUpgrade::Nu5, all_previous_outputs)
        .expect("sighasher creation should succeed");
    let sighash = sighasher.sighash(canonical_hash_type, Some((0, lock_script_bytes.clone())));

    // Sign the sighash with the private key
    let msg = Message::from_digest(*sighash.as_ref());
    let signature = secp256k1::ecdsa::sign(msg, &secret_key);
    let der_sig = signature.serialize_der();

    // Build the unlock script: <sig_len> <DER_sig || hash_type_byte> <pubkey_len> <pubkey>
    let mut unlock_script_bytes = Vec::new();
    // Push signature + hash_type byte
    let sig_with_hashtype_len = der_sig.len() + 1;
    unlock_script_bytes.push(sig_with_hashtype_len as u8);
    unlock_script_bytes.extend_from_slice(&der_sig);
    unlock_script_bytes.push(sig_hash_type_byte);
    // Push compressed public key (33 bytes)
    unlock_script_bytes.push(pubkey_bytes.len() as u8);
    unlock_script_bytes.extend_from_slice(&pubkey_bytes);

    // Rebuild the V5 transaction with the real unlock script
    let final_tx = Transaction::test_v5(
        NetworkUpgrade::Nu5,
        vec![transparent::Input::PrevOut {
            outpoint: transparent::OutPoint {
                hash: transaction::Hash([0u8; 32]),
                index: 0,
            },
            unlock_script: transparent::Script::new(&unlock_script_bytes),
            sequence: u32::MAX,
        }],
        vec![transparent::Output {
            value: 9000_0000u64.try_into().expect("valid amount"),
            lock_script: transparent::Script::new(&[0x00]),
        }],
        LockTime::unlocked(),
        block::Height(0),
    );

    let verifier = super::CachedFfiTransaction::new(
        Arc::new(final_tx),
        Arc::new(vec![previous_output]),
        NetworkUpgrade::Nu5,
    )
    .expect("network upgrade should be valid for v5 tx");

    verifier.is_valid(0)
}

/// Baseline: a standard V5 P2PKH spend with SIGHASH_ALL (0x01) passes verification.
/// Both Zebra and zcashd accept this.
#[test]
fn sighash_divergence_v5_p2pkh_canonical_sighash_all() {
    let _init_guard = zebra_test::init();

    build_and_verify_v5_p2pkh(HashType::ALL, 0x01)
        .expect("canonical SIGHASH_ALL (0x01) should be accepted");
}

/// Baseline: a standard V5 P2PKH spend with SIGHASH_ALL|ANYONECANPAY (0x81) passes.
/// Both Zebra and zcashd accept this.
#[test]
fn sighash_divergence_v5_p2pkh_canonical_sighash_all_anyonecanpay() {
    let _init_guard = zebra_test::init();

    build_and_verify_v5_p2pkh(HashType::ALL | HashType::ANYONECANPAY, 0x81)
        .expect("canonical SIGHASH_ALL|ANYONECANPAY (0x81) should be accepted");
}

/// V5 P2PKH spend with malformed hash_type 0x84 is now rejected.
///
/// 0x84 has undefined bits set: 0x84 ∉ {0x01, 0x02, 0x03, 0x81, 0x82, 0x83}.
/// The callback now checks raw_bits() and returns None for v5+ transactions
/// with undefined hash_type values, matching zcashd's SighashType::parse behavior.
///
/// Before the fix, Zebra accepted this (canonicalizing 0x84 → 0x81).
#[test]
fn sighash_divergence_v5_p2pkh_malformed_0x84_rejected() {
    let _init_guard = zebra_test::init();

    let result = build_and_verify_v5_p2pkh(HashType::ALL | HashType::ANYONECANPAY, 0x84);

    assert!(
        result.is_err(),
        "Malformed hash_type 0x84 should be rejected for v5 transactions, \
         matching zcashd behavior"
    );
}

/// V5 P2PKH spend with malformed hash_type 0x50 is now rejected.
///
/// 0x50 has undefined bits set: 0x50 ∉ {0x01, 0x02, 0x03, 0x81, 0x82, 0x83}.
/// The callback now checks raw_bits() and returns None for v5+ transactions
/// with undefined hash_type values, matching zcashd's SighashType::parse behavior.
///
/// Before the fix, Zebra accepted this (canonicalizing 0x50 → 0x01).
#[test]
fn sighash_divergence_v5_p2pkh_malformed_0x50_rejected() {
    let _init_guard = zebra_test::init();

    let result = build_and_verify_v5_p2pkh(HashType::ALL, 0x50);

    assert!(
        result.is_err(),
        "Malformed hash_type 0x50 should be rejected for v5 transactions, \
         matching zcashd behavior"
    );
}

/// Negative test: V5 P2PKH spend with malformed hash_type 0x84 but signed with
/// the WRONG canonical type (ALL instead of ALL|ANYONECANPAY).
///
/// This produces a sighash mismatch: the signature was created over ALL's sighash,
/// but Zebra canonicalizes 0x84 to ALL|ANYONECANPAY and computes that sighash.
/// The signature doesn't verify → both Zebra and zcashd reject.
///
/// This confirms the issue is specifically about canonicalization mapping to the
/// correct sighash, not a generic signature bypass.
#[test]
fn sighash_divergence_v5_p2pkh_malformed_0x84_wrong_canonical_type_rejected() {
    let _init_guard = zebra_test::init();

    // Sign with ALL (0x01), but put 0x84 which canonicalizes to ALL|ANYONECANPAY (0x81).
    // The sighash mismatch causes verification failure.
    let result = build_and_verify_v5_p2pkh(HashType::ALL, 0x84);

    assert!(
        result.is_err(),
        "Malformed hash_type 0x84 signed with wrong canonical type should be rejected \
         by both Zebra and zcashd (sighash mismatch)"
    );
}

/// Build a V5 transaction with two transparent inputs and one transparent output,
/// sign the input at `signed_input_index` with SIGHASH_SINGLE (or
/// SIGHASH_SINGLE|ANYONECANPAY when `anyone_can_pay` is set) using whatever
/// digest Zebra computes for that input, and run that input through the script
/// verifier.
///
/// This reproduces the ZIP-244 §S.2a "no corresponding output" scenario from
/// GHSA-cwfq-rfcr-8hmp: the transaction has fewer transparent outputs than
/// inputs, so for `signed_input_index >= 1` there is no `vout[k]` for the input
/// being signed. `zcashd` rejects this at script verification; before the fix,
/// Zebra accepted it because librustzcash returned a digest computed from an
/// empty output list instead of failing.
fn build_and_verify_v5_p2pkh_single_with_missing_output(
    signed_input_index: usize,
    anyone_can_pay: bool,
) -> std::result::Result<(), crate::Error> {
    use ripemd::{Digest as _, Ripemd160};
    use secp256k1::{Message, SecretKey};
    use sha2::Sha256;

    assert!(signed_input_index < 2, "test fixture only has two inputs");

    let secret_key = SecretKey::from_secret_bytes([0xcd; 32]).expect("valid secret key");
    let public_key = secp256k1::PublicKey::from_secret_key(&secret_key);
    let pubkey_bytes = public_key.serialize();

    // Standard P2PKH lock script reused for every prevout.
    let sha_hash = Sha256::digest(pubkey_bytes);
    let pub_key_hash: [u8; 20] = Ripemd160::digest(sha_hash).into();
    let mut lock_script_bytes = vec![0x76, 0xa9, 0x14];
    lock_script_bytes.extend_from_slice(&pub_key_hash);
    lock_script_bytes.push(0x88);
    lock_script_bytes.push(0xac);
    let lock_script = transparent::Script::new(&lock_script_bytes);

    let prevout = || transparent::Output {
        value: 1_0000_0000u64.try_into().expect("valid amount"),
        lock_script: lock_script.clone(),
    };
    let all_previous_outputs = Arc::new(vec![prevout(), prevout()]);

    // Two inputs, one output: any input at index >= 1 has no corresponding
    // output for SIGHASH_SINGLE.
    let make_tx = |unlock_scripts: [Vec<u8>; 2]| {
        Transaction::test_v5(
            NetworkUpgrade::Nu5,
            vec![
                transparent::Input::PrevOut {
                    outpoint: transparent::OutPoint {
                        hash: transaction::Hash([0u8; 32]),
                        index: 0,
                    },
                    unlock_script: transparent::Script::new(&unlock_scripts[0]),
                    sequence: u32::MAX,
                },
                transparent::Input::PrevOut {
                    outpoint: transparent::OutPoint {
                        hash: transaction::Hash([1u8; 32]),
                        index: 0,
                    },
                    unlock_script: transparent::Script::new(&unlock_scripts[1]),
                    sequence: u32::MAX,
                },
            ],
            vec![transparent::Output {
                value: 1_5000_0000u64.try_into().expect("valid amount"),
                lock_script: transparent::Script::new(&[0x00]),
            }],
            LockTime::unlocked(),
            block::Height(0),
        )
    };

    let placeholder_tx = make_tx([Vec::new(), Vec::new()]);

    let canonical_hash_type = if anyone_can_pay {
        HashType::SINGLE | HashType::ANYONECANPAY
    } else {
        HashType::SINGLE
    };
    let raw_hash_type_byte = if anyone_can_pay { 0x83u8 } else { 0x03u8 };

    let sighasher = SigHasher::new(
        &placeholder_tx,
        NetworkUpgrade::Nu5,
        all_previous_outputs.clone(),
    )
    .expect("sighasher creation should succeed");
    let sighash = sighasher.sighash(
        canonical_hash_type,
        Some((signed_input_index, lock_script_bytes.clone())),
    );

    let msg = Message::from_digest(*sighash.as_ref());
    let signature = secp256k1::ecdsa::sign(msg, &secret_key);
    let der_sig = signature.serialize_der();

    let mut signed_unlock = Vec::new();
    signed_unlock.push((der_sig.len() + 1) as u8);
    signed_unlock.extend_from_slice(&der_sig);
    signed_unlock.push(raw_hash_type_byte);
    signed_unlock.push(pubkey_bytes.len() as u8);
    signed_unlock.extend_from_slice(&pubkey_bytes);

    // Other input is left empty; it isn't being verified by this call.
    let mut unlock_scripts: [Vec<u8>; 2] = [Vec::new(), Vec::new()];
    unlock_scripts[signed_input_index] = signed_unlock;

    let final_tx = make_tx(unlock_scripts);

    let verifier = super::CachedFfiTransaction::new(
        Arc::new(final_tx),
        all_previous_outputs,
        NetworkUpgrade::Nu5,
    )
    .expect("network upgrade should be valid for v5 tx");
    verifier.is_valid(signed_input_index)
}

/// V5 SIGHASH_SINGLE on input 1 of a 2-in/1-out transaction must be rejected:
/// there is no `vout[1]` to commit to.
///
/// Before the fix, Zebra accepted this because librustzcash returns a digest
/// computed from an empty output list when the input index is past the output
/// vector. ZIP-244 §S.2a requires consensus-level rejection; zcashd enforces it.
#[test]
fn sighash_divergence_v5_sighash_single_no_corresponding_output_rejected() {
    let _init_guard = zebra_test::init();

    let result = build_and_verify_v5_p2pkh_single_with_missing_output(1, false);

    assert!(
        result.is_err(),
        "V5 SIGHASH_SINGLE with no corresponding output must fail script verification, \
         matching zcashd (ZIP-244 §S.2a)"
    );
}

/// Same as above with SIGHASH_SINGLE|ANYONECANPAY (0x83). The
/// corresponding-output rule applies regardless of the ANYONECANPAY flag.
#[test]
fn sighash_divergence_v5_sighash_single_anyonecanpay_no_corresponding_output_rejected() {
    let _init_guard = zebra_test::init();

    let result = build_and_verify_v5_p2pkh_single_with_missing_output(1, true);

    assert!(
        result.is_err(),
        "V5 SIGHASH_SINGLE|ANYONECANPAY with no corresponding output must fail script \
         verification, matching zcashd (ZIP-244 §S.2a)"
    );
}

/// Positive control: SIGHASH_SINGLE on input 0 of a 2-in/1-out transaction is
/// valid because `vout[0]` exists. This guards against the new check rejecting
/// legitimate SIGHASH_SINGLE spends.
#[test]
fn sighash_divergence_v5_sighash_single_with_corresponding_output_accepted() {
    let _init_guard = zebra_test::init();

    build_and_verify_v5_p2pkh_single_with_missing_output(0, false)
        .expect("V5 SIGHASH_SINGLE on an input with a corresponding output should be accepted");
}

/// Build a V4 P2PKH transparent spend, sign it under the supplied raw `hash_type`
/// byte using the V4 raw-byte sighash semantics, and run it through the script
/// verifier.
///
/// `zcashd` serializes the full raw `hash_type` byte into the V4 sighash
/// preimage (only masking with 0x1f for selection logic). Before the V4 fix,
/// Zebra canonicalized the byte before computing the sighash, so a tx using
/// e.g. `0x41` would be accepted by `zcashd` but rejected by Zebra (digest
/// mismatch). With the V4 fix, both implementations compute the same digest
/// and Zebra accepts.
fn build_and_verify_v4_p2pkh(sig_hash_type_byte: u8) -> std::result::Result<(), crate::Error> {
    use ripemd::{Digest as _, Ripemd160};
    use secp256k1::{Message, SecretKey};
    use sha2::Sha256;

    let secret_key = SecretKey::from_secret_bytes([0xcd; 32]).expect("valid secret key");
    let public_key = secp256k1::PublicKey::from_secret_key(&secret_key);
    let pubkey_bytes = public_key.serialize();

    let sha_hash = Sha256::digest(pubkey_bytes);
    let pub_key_hash: [u8; 20] = Ripemd160::digest(sha_hash).into();
    let mut lock_script_bytes = vec![0x76, 0xa9, 0x14];
    lock_script_bytes.extend_from_slice(&pub_key_hash);
    lock_script_bytes.push(0x88);
    lock_script_bytes.push(0xac);
    let lock_script = transparent::Script::new(&lock_script_bytes);

    let previous_output = transparent::Output {
        value: 1_0000_0000u64.try_into().expect("valid amount"),
        lock_script: lock_script.clone(),
    };

    let placeholder_tx = Transaction::test_v4(
        vec![transparent::Input::PrevOut {
            outpoint: transparent::OutPoint {
                hash: transaction::Hash([0u8; 32]),
                index: 0,
            },
            unlock_script: transparent::Script::new(&[]),
            sequence: u32::MAX,
        }],
        vec![transparent::Output {
            value: 9000_0000u64.try_into().expect("valid amount"),
            lock_script: transparent::Script::new(&[0x00]),
        }],
        LockTime::unlocked(),
        block::Height(0),
    );

    let all_previous_outputs = Arc::new(vec![previous_output.clone()]);
    let sighasher = SigHasher::new(
        &placeholder_tx,
        NetworkUpgrade::Canopy,
        all_previous_outputs,
    )
    .expect("sighasher creation should succeed");

    // V4: use the raw byte to match zcashd's preimage semantics.
    let sighash =
        sighasher.sighash_v4_raw(sig_hash_type_byte, Some((0, lock_script_bytes.clone())));

    let msg = Message::from_digest(*sighash.as_ref());
    let signature = secp256k1::ecdsa::sign(msg, &secret_key);
    let der_sig = signature.serialize_der();

    let mut unlock_script_bytes = Vec::new();
    let sig_with_hashtype_len = der_sig.len() + 1;
    unlock_script_bytes.push(sig_with_hashtype_len as u8);
    unlock_script_bytes.extend_from_slice(&der_sig);
    unlock_script_bytes.push(sig_hash_type_byte);
    unlock_script_bytes.push(pubkey_bytes.len() as u8);
    unlock_script_bytes.extend_from_slice(&pubkey_bytes);

    let final_tx = Transaction::test_v4(
        vec![transparent::Input::PrevOut {
            outpoint: transparent::OutPoint {
                hash: transaction::Hash([0u8; 32]),
                index: 0,
            },
            unlock_script: transparent::Script::new(&unlock_script_bytes),
            sequence: u32::MAX,
        }],
        vec![transparent::Output {
            value: 9000_0000u64.try_into().expect("valid amount"),
            lock_script: transparent::Script::new(&[0x00]),
        }],
        LockTime::unlocked(),
        block::Height(0),
    );

    let verifier = super::CachedFfiTransaction::new(
        Arc::new(final_tx),
        Arc::new(vec![previous_output]),
        NetworkUpgrade::Canopy,
    )
    .expect("network upgrade should be valid for v4 tx");

    verifier.is_valid(0)
}

/// Variant A regression: V4 P2PKH spend with non-canonical hash_type 0x41 is accepted.
///
/// `zcashd` serializes the raw 0x41 byte into the V4 sighash preimage. Before the
/// V4 fix, Zebra canonicalized 0x41 → ALL (0x01) before computing the sighash,
/// producing a different digest than the one signed and rejecting the tx — a
/// consensus split where `zcashd` accepted what Zebra rejected.
///
/// With the V4 fix, the callback routes V4 transactions through `sighash_v4_raw`
/// using the raw byte, so the digests match and Zebra accepts.
#[test]
fn sighash_divergence_v4_p2pkh_extra_bits_0x41_accepted() {
    let _init_guard = zebra_test::init();

    build_and_verify_v4_p2pkh(0x41)
        .expect("V4 spend with non-canonical hash_type 0x41 should be accepted, matching zcashd");
}

/// Unit-level: for canonical bytes, `sighash_v4_raw` produces the same digest
/// as the typed `sighash` API. This guards against regressions in the new V4
/// raw-byte path on canonical inputs.
#[test]
fn sighash_divergence_v4_raw_canonical_matches_typed() {
    let _init_guard = zebra_test::init();

    let lock_script = transparent::Script::new(&[
        0x76, 0xa9, 0x14, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x88, 0xac,
    ]);
    let previous_output = transparent::Output {
        value: 1_0000_0000u64.try_into().expect("valid amount"),
        lock_script: lock_script.clone(),
    };

    let tx = Transaction::test_v4(
        vec![transparent::Input::PrevOut {
            outpoint: transparent::OutPoint {
                hash: transaction::Hash([0u8; 32]),
                index: 0,
            },
            unlock_script: transparent::Script::new(&[]),
            sequence: u32::MAX,
        }],
        vec![transparent::Output {
            value: 9000_0000u64.try_into().expect("valid amount"),
            lock_script: transparent::Script::new(&[0x00]),
        }],
        LockTime::unlocked(),
        block::Height(0),
    );

    let sighasher = SigHasher::new(&tx, NetworkUpgrade::Canopy, Arc::new(vec![previous_output]))
        .expect("sighasher creation should succeed");

    let script_code = lock_script.as_raw_bytes().to_vec();

    let canonical_pairs: &[(HashType, u8)] = &[
        (HashType::ALL, 0x01),
        (HashType::NONE, 0x02),
        (HashType::SINGLE, 0x03),
        (HashType::ALL_ANYONECANPAY, 0x81),
        (HashType::NONE_ANYONECANPAY, 0x82),
        (HashType::SINGLE_ANYONECANPAY, 0x83),
    ];

    for &(typed, raw) in canonical_pairs {
        let typed_digest = sighasher.sighash(typed, Some((0, script_code.clone())));
        let raw_digest = sighasher.sighash_v4_raw(raw, Some((0, script_code.clone())));
        let typed_bytes: [u8; 32] = typed_digest.into();
        let raw_bytes: [u8; 32] = raw_digest.into();
        assert_eq!(
            typed_bytes, raw_bytes,
            "sighash_v4_raw({raw:#x}) should equal typed sighash for canonical input"
        );
    }
}

/// Test that `HashType::from_bits` with `is_strict=false` canonicalizes undefined raw hash_type
/// bytes instead of rejecting them. This is the root cause of the sighash consensus divergence:
///
/// - zcashd rejects undefined raw hash_type values for v5 transactions in `SighashType::parse`
/// - Zebra receives a canonicalized `HashType` through the FFI callback (which uses
///   `from_bits(hash_type, false)`) and computes a sighash for the canonical type
///
/// See docs/analysis/sighash_consensus_divergence_report.md for full details.
#[test]
fn sighash_divergence_from_bits_canonicalization() {
    let _init_guard = zebra_test::init();

    // These raw hash_type bytes are NOT valid for v5 transactions.
    // zcashd rejects them in SighashType::parse (transaction_ffi.rs:267-273).
    // Valid v5 values are: {0x01, 0x02, 0x03, 0x81, 0x82, 0x83}.
    let invalid_raw_bytes: &[(i32, &str)] = &[
        (
            0x84,
            "0x84: undefined bits set, canonicalizes to ALL|ANYONECANPAY (0x81)",
        ),
        (
            0x50,
            "0x50: undefined bits set, canonicalizes to ALL (0x01)",
        ),
        (
            0x00,
            "0x00: no signed_outputs bits set, canonicalizes to ALL (0x01)",
        ),
        (
            0x04,
            "0x04: undefined lower bits, canonicalizes to ALL (0x01)",
        ),
        (
            0xFF,
            "0xFF: all bits set, canonicalizes to SINGLE|ANYONECANPAY (0x83)",
        ),
        (
            0x85,
            "0x85: undefined bits set, canonicalizes to ALL|ANYONECANPAY (0x81)",
        ),
    ];

    for &(raw_byte, description) in invalid_raw_bytes {
        // Non-strict mode (what libzcash_script uses in the callback): SUCCEEDS
        // This is the lossy conversion that causes the divergence.
        let non_strict_result = zcash_script::signature::HashType::from_bits(raw_byte, false);
        assert!(
            non_strict_result.is_ok(),
            "from_bits({raw_byte:#x}, false) should succeed (canonicalize) but failed: {description}"
        );

        // Strict mode: REJECTS (matching zcashd v5 behavior)
        let strict_result = zcash_script::signature::HashType::from_bits(raw_byte, true);
        assert!(
            strict_result.is_err(),
            "from_bits({raw_byte:#x}, true) should reject undefined bits but succeeded: {description}"
        );
    }

    // Verify that all six valid canonical values pass both strict and non-strict.
    let valid_raw_bytes: &[i32] = &[0x01, 0x02, 0x03, 0x81, 0x82, 0x83];
    for &raw_byte in valid_raw_bytes {
        assert!(
            zcash_script::signature::HashType::from_bits(raw_byte, false).is_ok(),
            "valid byte {raw_byte:#x} should pass non-strict"
        );
        assert!(
            zcash_script::signature::HashType::from_bits(raw_byte, true).is_ok(),
            "valid byte {raw_byte:#x} should pass strict"
        );
    }
}

/// Regression test for [GHSA-jv4h-j224-23cc] (Trigger A, "Coinbase Hidden Legacy Sigops").
///
/// zcashd's `GetLegacySigOpCount()` counts sigops in the coinbase input's `scriptSig`. Zebra
/// previously skipped the coinbase input entirely, so a miner could hide up to ~98 sigops (the
/// coinbase script length limit is 100 bytes) inside the coinbase `scriptSig` and avoid them being
/// charged against `MAX_BLOCK_SIGOPS`.
///
/// This test builds a v5 coinbase transaction whose `miner_data` consists entirely of `OP_CHECKSIG`
/// (`0xac`) bytes and asserts that `tx.sigops()` now returns the expected count covering every
/// `OP_CHECKSIG`.
///
/// [GHSA-jv4h-j224-23cc]: https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-jv4h-j224-23cc
#[test]
fn count_coinbase_legacy_sigops_includes_coinbase_script() -> Result<()> {
    let _init_guard = zebra_test::init();

    // 80 bytes of OP_CHECKSIG fits within the 100-byte coinbase script limit
    // even after the height prefix.
    const OP_CHECKSIG: u8 = 0xac;
    let miner_data = vec![OP_CHECKSIG; 80];

    let dummy_output_script = transparent::Script::new(&[0x51]); // OP_TRUE
    let output_amount = zebra_chain::amount::Amount::try_from(1_000_000)?;

    // Use a height after NU5 activation on Mainnet so v5 is the effective version.
    let network = Network::Mainnet;
    let height = NetworkUpgrade::Nu5
        .activation_height(&network)
        .expect("NU5 has a Mainnet activation height");

    let tx = Transaction::test_v5(
        NetworkUpgrade::Nu5,
        vec![transparent::Input::Coinbase {
            height,
            data: miner_data,
            sequence: 0xffff_ffff,
        }],
        vec![transparent::Output {
            value: output_amount,
            lock_script: dummy_output_script,
        }],
        LockTime::unlocked(),
        Height(0),
    );
    let _ = network;

    // Before the fix, Zebra's `Sigops` impl skipped the coinbase input and returned 0 for a
    // coinbase with no OP_CHECKSIG in its outputs. After the fix, every OP_CHECKSIG in the coinbase
    // `scriptSig` must be counted.
    let sigops = tx.sigops();
    assert_eq!(
        sigops, 80,
        "coinbase scriptSig OP_CHECKSIG bytes must be counted against \
         MAX_BLOCK_SIGOPS (zcashd parity, GHSA-jv4h-j224-23cc)"
    );

    Ok(())
}

/// Regression test for [GHSA-jv4h-j224-23cc] (Trigger B, "Aggregate P2SH Sigops").
///
/// zcashd's `GetP2SHSigOpCount()` parses the redeem script (the last push in each P2SH input's
/// `scriptSig`) with `accurate=true` and sums the sigops across all inputs. Previously Zebra only
/// did this in the mempool policy, so a block containing P2SH inputs whose aggregate redeem-script
/// sigops exceeded `MAX_BLOCK_SIGOPS` could be accepted by Zebra but rejected by zcashd as
/// `bad-blk-sigops`.
///
/// This test exercises the free function `zebra_script::p2sh_sigop_count` directly on a synthetic
/// transaction with one P2SH input whose redeem script is 15 x OP_CHECKSIG.
///
/// [GHSA-jv4h-j224-23cc]: https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-jv4h-j224-23cc
#[test]
fn p2sh_sigop_count_counts_redeem_script() -> Result<()> {
    let _init_guard = zebra_test::init();

    const OP_CHECKSIG: u8 = 0xac;
    const OP_HASH160: u8 = 0xa9;
    const OP_EQUAL: u8 = 0x87;

    // Redeem script: 15 x OP_CHECKSIG. Each OP_CHECKSIG counts as 1.
    let redeem_script = vec![OP_CHECKSIG; 15];

    // scriptSig consists solely of a direct push of the redeem script. For a 15-byte payload we can
    // use the literal-length push opcode (0x01..=0x4b), which is just the length byte followed by
    // the data.
    let mut unlock_bytes = Vec::new();
    unlock_bytes.push(redeem_script.len() as u8);
    unlock_bytes.extend_from_slice(&redeem_script);
    let unlock_script = transparent::Script::new(&unlock_bytes);

    // scriptPubKey: OP_HASH160 <20 bytes> OP_EQUAL. The 20-byte payload value is irrelevant here:
    // `is_pay_to_script_hash()` only checks the length (23) and the surrounding opcodes.
    let mut lock_bytes = Vec::with_capacity(23);
    lock_bytes.push(OP_HASH160);
    lock_bytes.push(0x14);
    lock_bytes.extend_from_slice(&[0u8; 20]);
    lock_bytes.push(OP_EQUAL);
    let lock_script = transparent::Script::new(&lock_bytes);

    // Build a minimal non-coinbase transaction with a single P2SH input.
    let input = transparent::Input::PrevOut {
        outpoint: transparent::OutPoint {
            hash: zebra_chain::transaction::Hash([0u8; 32]),
            index: 0,
        },
        unlock_script,
        sequence: u32::MAX,
    };

    let spent_output = transparent::Output {
        value: zebra_chain::amount::Amount::try_from(1_000_000)?,
        lock_script,
    };

    let tx = Transaction::test_v5(
        NetworkUpgrade::Nu5,
        vec![input],
        vec![spent_output.clone()],
        LockTime::unlocked(),
        Height(0),
    );

    assert_eq!(
        p2sh_sigop_count(&tx, std::slice::from_ref(&spent_output)),
        15,
        "P2SH redeem-script sigops must be counted against block-path \
         MAX_BLOCK_SIGOPS (zcashd parity, GHSA-jv4h-j224-23cc)"
    );

    // The `CachedFfiTransaction::p2sh_sigops()` method must delegate to the same counter, so the
    // block-verifier path yields the same count.
    let cached = super::CachedFfiTransaction::new(
        Arc::new(tx),
        Arc::new(vec![spent_output]),
        NetworkUpgrade::Nu5,
    )
    .expect("network upgrade should be valid for tx");
    assert_eq!(cached.p2sh_sigops(), 15);

    Ok(())
}

/// Regression test: `p2sh_sigop_count` must agree with zcashd's
/// `GetP2SHSigOpCount()` when the redeem script contains a "disabled" opcode such as
/// `OP_CODESEPARATOR` (0xab).
#[test]
fn p2sh_sigop_count_matches_zcashd_when_redeem_script_contains_disabled_opcode() -> Result<()> {
    let _init_guard = zebra_test::init();

    const OP_HASH160: u8 = 0xa9;
    const OP_EQUAL: u8 = 0x87;
    const OP_CODESEPARATOR: u8 = 0xab; // "disabled" in the Rust parser; valid byte in zcashd's GetOp2
    const OP_CHECKMULTISIG: u8 = 0xae;

    // Redeem script: OP_CODESEPARATOR followed by 50 x OP_CHECKMULTISIG.
    // zcashd's GetSigOpCount(true): lastOpcode is OP_INVALIDOPCODE before the first
    // CHECKMULTISIG (and OP_CODESEPARATOR after it), so the `fAccurate && lastOpcode in
    // OP_1..=OP_16` branch never fires; every CHECKMULTISIG contributes the fallback
    // count of 20. Total: 50 * 20 = 1000.
    let mut redeem_script = vec![OP_CODESEPARATOR];
    redeem_script.extend(std::iter::repeat_n(OP_CHECKMULTISIG, 50));
    assert_eq!(redeem_script.len(), 51);

    // scriptSig: a single direct push of the 51-byte redeem script. 51 <= 0x4b, so the
    // literal-length push opcode is just the length byte followed by the payload.
    let mut unlock_bytes = Vec::with_capacity(1 + redeem_script.len());
    unlock_bytes.push(redeem_script.len() as u8);
    unlock_bytes.extend_from_slice(&redeem_script);
    let unlock_script = transparent::Script::new(&unlock_bytes);

    // scriptPubKey: OP_HASH160 <20 bytes> OP_EQUAL. The hash value is irrelevant: only
    // the shape (23 bytes, surrounding opcodes) is checked by `is_pay_to_script_hash`.
    let mut lock_bytes = Vec::with_capacity(23);
    lock_bytes.push(OP_HASH160);
    lock_bytes.push(0x14);
    lock_bytes.extend_from_slice(&[0u8; 20]);
    lock_bytes.push(OP_EQUAL);
    let lock_script = transparent::Script::new(&lock_bytes);

    let input = transparent::Input::PrevOut {
        outpoint: transparent::OutPoint {
            hash: zebra_chain::transaction::Hash([0u8; 32]),
            index: 0,
        },
        unlock_script,
        sequence: u32::MAX,
    };

    let spent_output = transparent::Output {
        value: zebra_chain::amount::Amount::try_from(1_000_000)?,
        lock_script,
    };

    let tx = Transaction::test_v5(
        NetworkUpgrade::Nu5,
        vec![input],
        vec![spent_output.clone()],
        LockTime::unlocked(),
        Height(0),
    );

    // zcashd's GetP2SHSigOpCount() returns 1000 here; Zebra's pure-Rust counter
    // short-circuits at the leading 0xab and returns 0. Failing this assertion is the
    // consensus-split bug.
    assert_eq!(
        p2sh_sigop_count(&tx, std::slice::from_ref(&spent_output)),
        1000,
        "P2SH redeem scripts containing a disabled opcode (e.g. OP_CODESEPARATOR) must \
         agree with zcashd's GetP2SHSigOpCount; the pure-Rust parser short-circuits on \
         disabled bytes, undercounting sigops and opening a chain split against zcashd"
    );

    // Same expectation through the block-verifier entry point.
    let cached = super::CachedFfiTransaction::new(
        Arc::new(tx),
        Arc::new(vec![spent_output]),
        NetworkUpgrade::Nu5,
    )
    .expect("network upgrade should be valid for tx");
    assert_eq!(
        cached.p2sh_sigops(),
        1000,
        "CachedFfiTransaction::p2sh_sigops must agree with zcashd on redeem scripts \
         containing disabled opcodes"
    );

    Ok(())
}

/// Non-P2SH inputs, and coinbase inputs, must contribute zero P2SH sigops regardless of what bytes
/// appear in their `scriptSig`. zcashd skips the coinbase input in [`GetP2SHSigOpCount()`].
///
/// [`GetP2SHSigOpCount()`]: https://github.com/zcash/zcash/blob/bad7f7eadbbb3466bebe3354266c7f69f607fcfd/src/main.cpp#L770-L772
#[test]
fn p2sh_sigop_count_is_zero_for_non_p2sh_and_coinbase() -> Result<()> {
    let _init_guard = zebra_test::init();

    const OP_CHECKSIG: u8 = 0xac;

    // Build a coinbase tx with OP_CHECKSIG-filled `miner_data`: legacy counting sees these (Trigger
    // A), but P2SH counting must not.
    let network = Network::Mainnet;
    let nu5_height = NetworkUpgrade::Nu5
        .activation_height(&network)
        .expect("NU5 has a Mainnet activation height");
    let dummy_output_script = transparent::Script::new(&[0x51]);
    let output_amount = zebra_chain::amount::Amount::try_from(1_000_000)?;
    let coinbase_tx = Transaction::test_v5(
        NetworkUpgrade::Nu5,
        vec![transparent::Input::Coinbase {
            height: nu5_height,
            data: vec![OP_CHECKSIG; 80],
            sequence: 0xffff_ffff,
        }],
        vec![transparent::Output {
            value: output_amount,
            lock_script: dummy_output_script.clone(),
        }],
        LockTime::unlocked(),
        Height(0),
    );
    let _ = &network;

    // Coinbase inputs have no spent output; zcashd passes an empty vector.
    assert_eq!(p2sh_sigop_count(&coinbase_tx, &[]), 0);

    // A non-P2SH (p2pkh-shaped) lock script must also yield 0 P2SH sigops, even if the scriptSig's
    // last push happens to contain OP_CHECKSIG.
    let p2pkh_lock = transparent::Script::new(&hex::decode(
        "76a914f47cac1e6fec195c055994e8064ffccce0044dd788ac",
    )?);
    let mut unlock_bytes = vec![0x01_u8]; // single-byte push
    unlock_bytes.push(OP_CHECKSIG);
    let input = transparent::Input::PrevOut {
        outpoint: transparent::OutPoint {
            hash: zebra_chain::transaction::Hash([0u8; 32]),
            index: 0,
        },
        unlock_script: transparent::Script::new(&unlock_bytes),
        sequence: u32::MAX,
    };
    let spent_output = transparent::Output {
        value: zebra_chain::amount::Amount::try_from(1_000_000)?,
        lock_script: p2pkh_lock,
    };
    let tx = Transaction::test_v5(
        NetworkUpgrade::Nu5,
        vec![input],
        vec![],
        LockTime::unlocked(),
        Height(0),
    );
    assert_eq!(p2sh_sigop_count(&tx, &[spent_output]), 0);

    Ok(())
}

/// End-to-end regression test for [GHSA-jv4h-j224-23cc].
///
/// Reproduces the consensus-split condition: a block whose true `zcashd` transparent sigop total
/// (legacy + P2SH, including coinbase legacy) exceeds `MAX_BLOCK_SIGOPS = 20000`. Before the fix,
/// Zebra computed a reduced total that fit under the limit and accepted such a block.
///
/// This test exercises the same accumulation the block verifier performs in
/// `zebra_consensus::block::verify_block` (`block.rs` `sigops += response.sigops()`), where each
/// transaction's contribution is `tx.sigops() + cached.p2sh_sigops()` (set in
/// `zebra_consensus::transaction.rs`'s `Block`-path response).
///
/// Asserts:
/// - the legacy-only total (Zebra's pre-fix accounting) is below the limit;
/// - the legacy + P2SH total (Zebra's post-fix, zcashd-equivalent accounting) exceeds the limit,
///   demonstrating the consensus split is now visible to the block verifier.
///
/// [GHSA-jv4h-j224-23cc]: https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-jv4h-j224-23cc
#[test]
fn block_sigop_total_includes_coinbase_and_p2sh() -> Result<()> {
    let _init_guard = zebra_test::init();

    /// Matches `zebra_consensus::MAX_BLOCK_SIGOPS`. Hard-coded to avoid a reverse dependency on
    /// `zebra-consensus`.
    const MAX_BLOCK_SIGOPS: u32 = 20_000;
    const OP_CHECKSIG: u8 = 0xac;
    const OP_HASH160: u8 = 0xa9;
    const OP_EQUAL: u8 = 0x87;

    // Surface A: 80 OP_CHECKSIG bytes hidden in the coinbase scriptSig
    // (the coinbase script length limit is 100 bytes, including the height prefix).
    let network = Network::Mainnet;
    let nu5_height = NetworkUpgrade::Nu5
        .activation_height(&network)
        .expect("NU5 has a Mainnet activation height");
    let dummy_output_script = transparent::Script::new(&[0x51]); // OP_TRUE
    let output_amount = zebra_chain::amount::Amount::try_from(1_000_000)?;
    let coinbase_tx = Transaction::test_v5(
        NetworkUpgrade::Nu5,
        vec![transparent::Input::Coinbase {
            height: nu5_height,
            data: vec![OP_CHECKSIG; 80],
            sequence: 0xffff_ffff,
        }],
        vec![transparent::Output {
            value: output_amount,
            lock_script: dummy_output_script,
        }],
        LockTime::unlocked(),
        Height(0),
    );
    let _ = &network;

    // Surface B: each non-coinbase transaction has one P2SH input whose
    // 15-byte redeem script is 15 x OP_CHECKSIG, contributing 15 P2SH
    // sigops (the maximum standard P2SH redeem-script sigop count).
    let redeem_script = vec![OP_CHECKSIG; 15];
    let mut unlock_bytes = vec![redeem_script.len() as u8];
    unlock_bytes.extend_from_slice(&redeem_script);
    let unlock_script = transparent::Script::new(&unlock_bytes);

    let mut lock_bytes = Vec::with_capacity(23);
    lock_bytes.push(OP_HASH160);
    lock_bytes.push(0x14);
    lock_bytes.extend_from_slice(&[0u8; 20]);
    lock_bytes.push(OP_EQUAL);
    let lock_script = transparent::Script::new(&lock_bytes);

    let p2sh_input = transparent::Input::PrevOut {
        outpoint: transparent::OutPoint {
            hash: zebra_chain::transaction::Hash([0u8; 32]),
            index: 0,
        },
        unlock_script,
        sequence: u32::MAX,
    };
    let p2sh_spent_output = transparent::Output {
        value: zebra_chain::amount::Amount::try_from(1_000_000)?,
        lock_script,
    };
    let p2sh_tx_template = Transaction::test_v5(
        NetworkUpgrade::Nu5,
        vec![p2sh_input],
        vec![],
        LockTime::unlocked(),
        Height(0),
    );

    // 1334 P2SH spends * 15 sigops = 20010 P2SH sigops.
    // Plus 80 coinbase legacy sigops = 20090 total, > MAX_BLOCK_SIGOPS.
    // The legacy-only total Zebra used to compute is 0 (pre-fix coinbase)
    // or 80 (post-fix coinbase), both well under the limit.
    const N_P2SH_TXS: u32 = 1334;
    let spent_outputs = std::slice::from_ref(&p2sh_spent_output);

    let coinbase_legacy = coinbase_tx.sigops();
    let p2sh_legacy = p2sh_tx_template.sigops();
    let p2sh_per_tx = p2sh_sigop_count(&p2sh_tx_template, spent_outputs);
    assert_eq!(coinbase_legacy, 80, "coinbase legacy sigops (Surface A)");
    assert_eq!(p2sh_per_tx, 15, "per-tx P2SH sigops (Surface B)");

    // Post-fix accounting matches what the block verifier accumulates in
    // `zebra_consensus::block::verify_block` via `response.sigops()`, where the response is built
    // in `zebra_consensus::transaction.rs`'s `Block`-path arm as `tx.sigops() +
    // cached.p2sh_sigops()`.
    //
    // Non-coinbase txs contribute legacy sigops from their inputs and outputs; here `p2sh_legacy`
    // is 0 (the redeem script bytes inside the scriptSig are NOT executed at the legacy level for a
    // literal push-only scriptSig).
    let post_fix_total = coinbase_legacy
        .saturating_add(N_P2SH_TXS.saturating_mul(p2sh_legacy.saturating_add(p2sh_per_tx)));

    assert!(
        post_fix_total > MAX_BLOCK_SIGOPS,
        "post-fix accounting must exceed MAX_BLOCK_SIGOPS to demonstrate \
         the consensus split is now visible: got {post_fix_total}"
    );

    Ok(())
}

/// Calling `is_valid` when `all_previous_outputs.len()` differs from `transaction.inputs().len()`
/// must return `Error::TxIndex`, even when the requested `input_index` is in range for
/// `all_previous_outputs`. This guards against verifying a script against a misaligned
/// previous output.
#[test]
fn is_valid_rejects_mismatched_previous_outputs_length() {
    let _init_guard = zebra_test::init();

    let transaction = SCRIPT_TX
        .zcash_deserialize_into::<Arc<zebra_chain::transaction::Transaction>>()
        .expect("test fixture deserializes");

    // SCRIPT_TX has exactly one input. Pass two previous outputs so `.get(0)` succeeds
    // but the lengths disagree.
    let output = Output {
        value: (212 * u64::pow(10, 8)).try_into().expect("valid amount"),
        lock_script: transparent::Script::new(&SCRIPT_PUBKEY),
    };
    let mismatched_outputs = Arc::new(vec![output.clone(), output]);

    let verifier =
        super::CachedFfiTransaction::new(transaction, mismatched_outputs, NetworkUpgrade::Blossom)
            .expect("constructor accepts mismatched-length outputs");

    let err = verifier
        .is_valid(0)
        .expect_err("mismatched length must be rejected by is_valid");
    assert_eq!(err, super::Error::TxIndex);
}

/// Calling `is_valid` with an `input_index` past the end of `all_previous_outputs` must
/// return `Error::TxIndex` instead of panicking.
#[test]
fn is_valid_rejects_out_of_range_input_index() {
    let _init_guard = zebra_test::init();

    let transaction = SCRIPT_TX
        .zcash_deserialize_into::<Arc<zebra_chain::transaction::Transaction>>()
        .expect("test fixture deserializes");
    let output = Output {
        value: (212 * u64::pow(10, 8)).try_into().expect("valid amount"),
        lock_script: transparent::Script::new(&SCRIPT_PUBKEY),
    };
    let previous_outputs = Arc::new(vec![output]);

    let verifier =
        super::CachedFfiTransaction::new(transaction, previous_outputs, NetworkUpgrade::Blossom)
            .expect("matched-length construction succeeds");

    // SCRIPT_TX has one input at index 0; index 1 is out of range.
    let err = verifier
        .is_valid(1)
        .expect_err("out-of-range input_index must error, not panic");
    assert_eq!(err, super::Error::TxIndex);
}

/// Regression test for the libzcash_script stale-sighash-buffer bypass.
///
/// Construct a V5 transaction whose scriptPubKey is:
///
/// ```text
/// <pubkey> OP_CHECKSIGVERIFY <pubkey> OP_CHECKSIG
/// ```
///
/// and whose scriptSig pushes two signatures over the same canonical
/// `SIGHASH_ALL` (0x01) digest, the first tagged with an *invalid* V5
/// hash-type byte (0x50) and the second tagged with the canonical 0x01:
///
/// ```text
/// <der_sig || 0x50>   (pushed first → bottom of stack)
/// <der_sig || 0x01>   (pushed second → top of stack)
/// ```
///
/// Script evaluation then:
///
/// 1. Consumes `<der_sig || 0x01>` via `OP_CHECKSIGVERIFY`. Zebra's callback
///    returns the canonical SIGHASH_ALL digest, the C++ verifier fills its
///    stack-local `sighashArray` with that digest, and the signature passes.
/// 2. Consumes `<der_sig || 0x50>` via `OP_CHECKSIG`. Zebra's callback sees
///    an invalid V5 hash-type byte. Prior to this fix the callback returned
///    `None`, libzcash_script silently wrote nothing to the C++ buffer, and
///    the C++ `CheckSig` verified the signature against the stale
///    SIGHASH_ALL digest from step 1 — accepting a spend that `zcashd`
///    rejects and splitting Zebra nodes from `zcashd` nodes.
///
/// Zebra now uses the Rust `zcash_script` interpreter, where a `None` sighash
/// fails only that signature check, so the second signature fails to verify and
/// `is_valid` returns an error, matching `zcashd`. This test keeps that spend
/// rejected.
#[test]
fn stale_sighash_buffer_v5_two_checksig_rejected() {
    use secp256k1::{Message, SecretKey};

    let _init_guard = zebra_test::init();

    let secret_key = SecretKey::from_secret_bytes([0xcd; 32]).expect("valid secret key");
    let public_key = secp256k1::PublicKey::from_secret_key(&secret_key);
    let pubkey_bytes = public_key.serialize();

    // scriptPubKey: <0x21> <pubkey 33 bytes> OP_CHECKSIGVERIFY
    //               <0x21> <pubkey 33 bytes> OP_CHECKSIG
    // OP_CHECKSIGVERIFY = 0xad, OP_CHECKSIG = 0xac
    let mut lock_script_bytes = Vec::with_capacity(1 + 33 + 1 + 1 + 33 + 1);
    lock_script_bytes.push(0x21);
    lock_script_bytes.extend_from_slice(&pubkey_bytes);
    lock_script_bytes.push(0xad);
    lock_script_bytes.push(0x21);
    lock_script_bytes.extend_from_slice(&pubkey_bytes);
    lock_script_bytes.push(0xac);
    let lock_script = transparent::Script::new(&lock_script_bytes);

    let previous_output = transparent::Output {
        value: 1_0000_0000u64.try_into().expect("valid amount"),
        lock_script: lock_script.clone(),
    };

    // Placeholder V5 tx used to compute the sighash; the V5 (ZIP 244) sighash
    // does not depend on the unlock script contents, so we can sign, then
    // rebuild the transaction with the real unlock script.
    let placeholder_tx = Transaction::test_v5(
        NetworkUpgrade::Nu5,
        vec![transparent::Input::PrevOut {
            outpoint: transparent::OutPoint {
                hash: transaction::Hash([0u8; 32]),
                index: 0,
            },
            unlock_script: transparent::Script::new(&[]),
            sequence: u32::MAX,
        }],
        vec![transparent::Output {
            value: 9000_0000u64.try_into().expect("valid amount"),
            lock_script: transparent::Script::new(&[0x00]),
        }],
        LockTime::unlocked(),
        block::Height(0),
    );

    let all_previous_outputs = Arc::new(vec![previous_output.clone()]);
    let sighasher = SigHasher::new(&placeholder_tx, NetworkUpgrade::Nu5, all_previous_outputs)
        .expect("sighasher creation should succeed");

    // Canonical SIGHASH_ALL digest — this is the digest the attacker needs
    // the stale C++ buffer to still hold when the second CHECKSIG runs.
    let sighash = sighasher.sighash(HashType::ALL, Some((0, lock_script_bytes.clone())));
    let msg = Message::from_digest(*sighash.as_ref());
    let signature = secp256k1::ecdsa::sign(msg, &secret_key);
    let der_sig = signature.serialize_der();

    // scriptSig pushes:
    //   1. <der_sig || 0x50>  (bottom)
    //   2. <der_sig || 0x01>  (top, consumed by OP_CHECKSIGVERIFY first)
    let mut unlock_script_bytes = Vec::new();
    let sig_with_hashtype_len = (der_sig.len() + 1) as u8;

    unlock_script_bytes.push(sig_with_hashtype_len);
    unlock_script_bytes.extend_from_slice(&der_sig);
    unlock_script_bytes.push(0x50);

    unlock_script_bytes.push(sig_with_hashtype_len);
    unlock_script_bytes.extend_from_slice(&der_sig);
    unlock_script_bytes.push(0x01);

    let final_tx = Transaction::test_v5(
        NetworkUpgrade::Nu5,
        vec![transparent::Input::PrevOut {
            outpoint: transparent::OutPoint {
                hash: transaction::Hash([0u8; 32]),
                index: 0,
            },
            unlock_script: transparent::Script::new(&unlock_script_bytes),
            sequence: u32::MAX,
        }],
        vec![transparent::Output {
            value: 9000_0000u64.try_into().expect("valid amount"),
            lock_script: transparent::Script::new(&[0x00]),
        }],
        LockTime::unlocked(),
        block::Height(0),
    );

    let verifier = super::CachedFfiTransaction::new(
        Arc::new(final_tx),
        Arc::new(vec![previous_output]),
        NetworkUpgrade::Nu5,
    )
    .expect("network upgrade should be valid for v5 tx");

    assert!(
        verifier.is_valid(0).is_err(),
        "V5 tx exploiting the stale libzcash_script sighash buffer via \
         OP_CHECKSIGVERIFY + OP_CHECKSIG with an invalid second hash-type \
         byte (0x50) must be rejected, matching zcashd"
    );
}

/// Checks that a signature whose sighash can't be computed fails only its own `OP_CHECKSIG`.
///
/// The lock script is `<pubkey> OP_CHECKSIG OP_NOT`, so the spend is valid exactly when the
/// signature check fails and the script keeps running. zcashd's `CheckSig` returns false when
/// `SignatureHash` throws, so it accepts a v5 spend whose signature has an undefined hash type, or
/// `SIGHASH_SINGLE` without an output at the input's index. An interpreter that aborted on those
/// signatures would reject both spends.
///
/// The same signature with `SIGHASH_ALL` passes its check, so `OP_NOT` leaves a false value. This
/// shows that the first two spends are accepted because of their hash types.
#[test]
fn unavailable_sighash_fails_only_its_signature_check() {
    use secp256k1::{Message, SecretKey};

    let _init_guard = zebra_test::init();

    let secret_key = SecretKey::from_secret_bytes([0xcd; 32]).expect("valid secret key");
    let pubkey_bytes = secp256k1::PublicKey::from_secret_key(&secret_key).serialize();

    // <0x21> <pubkey 33 bytes> OP_CHECKSIG (0xac) OP_NOT (0x91)
    let mut lock_script_bytes = vec![0x21];
    lock_script_bytes.extend_from_slice(&pubkey_bytes);
    lock_script_bytes.extend_from_slice(&[0xac, 0x91]);

    let previous_outputs = Arc::new(vec![
        transparent::Output {
            value: 1_0000_0000u64.try_into().expect("valid amount"),
            lock_script: transparent::Script::new(&lock_script_bytes),
        };
        2
    ]);

    // Two inputs and one output, so the second input has no output at its index. The v5 sighash
    // doesn't depend on the unlock scripts, so the signed transaction can be rebuilt with them.
    let spend = |unlock_scripts: [&[u8]; 2]| {
        let inputs = unlock_scripts
            .into_iter()
            .zip(0..)
            .map(|(unlock_script, index)| transparent::Input::PrevOut {
                outpoint: transparent::OutPoint {
                    hash: transaction::Hash([0u8; 32]),
                    index,
                },
                unlock_script: transparent::Script::new(unlock_script),
                sequence: u32::MAX,
            })
            .collect();

        Transaction::test_v5(
            NetworkUpgrade::Nu5,
            inputs,
            vec![transparent::Output {
                value: 9000_0000u64.try_into().expect("valid amount"),
                lock_script: transparent::Script::new(&[0x00]),
            }],
            LockTime::unlocked(),
            block::Height(0),
        )
    };

    let sighasher = SigHasher::new(
        &spend([&[], &[]]),
        NetworkUpgrade::Nu5,
        previous_outputs.clone(),
    )
    .expect("NU5 has a consensus branch ID, and each input has a spent output");

    // Signs `input_index` with `SIGHASH_ALL`, then replaces the hash type byte.
    let is_valid = |input_index: usize, hash_type: u8| {
        let sighash = sighasher.sighash(
            HashType::ALL,
            Some((input_index, lock_script_bytes.clone())),
        );
        let signature =
            secp256k1::ecdsa::sign(Message::from_digest(*sighash.as_ref()), &secret_key);
        let der_signature = signature.serialize_der();

        let mut unlock_script = vec![u8::try_from(der_signature.len() + 1)
            .expect("a DER signature and its hash type fit in a direct push")];
        unlock_script.extend_from_slice(&der_signature);
        unlock_script.push(hash_type);

        let mut unlock_scripts: [&[u8]; 2] = [&[], &[]];
        unlock_scripts[input_index] = &unlock_script;

        super::CachedFfiTransaction::new(
            Arc::new(spend(unlock_scripts)),
            previous_outputs.clone(),
            NetworkUpgrade::Nu5,
        )
        .expect("NU5 has a consensus branch ID, and each input has a spent output")
        .is_valid(input_index)
    };

    assert_eq!(
        is_valid(0, 0x50),
        Ok(()),
        "an undefined v5 hash type fails only its signature check, matching zcashd"
    );
    assert_eq!(
        is_valid(1, 0x03),
        Ok(()),
        "SIGHASH_SINGLE without a corresponding output fails only its signature check, \
         matching zcashd"
    );

    for input_index in [0, 1] {
        assert_eq!(
            is_valid(input_index, 0x01),
            Err(super::Error::ScriptInvalid),
            "the SIGHASH_ALL signature passes its check, so OP_NOT leaves a false value"
        );
    }
}

#[test]
fn p2sh_sigop_count_uses_accurate_multisig_mode() -> Result<()> {
    let _init_guard = zebra_test::init();

    // P2SH redeem script: OP_1 <33-byte pubkey> OP_1 OP_CHECKMULTISIG (a 1-of-1 multisig).
    // zcashd's GetP2SHSigOpCount counts the redeem script with GetSigOpCount(true), so an
    // OP_N-prefixed CHECKMULTISIG counts as N (here 1). The legacy mode counts it as 20;
    // over-counting here lets a zcashd-valid block exceed Zebra's MAX_BLOCK_SIGOPS and splits
    // Zebra off the chain. This guards the accurate-mode P2SH counter.
    let mut redeem = vec![0x51u8, 0x21u8];
    redeem.extend_from_slice(&[0x02u8; 33]);
    redeem.extend_from_slice(&[0x51u8, 0xaeu8]);

    let mut unlock = vec![redeem.len() as u8];
    unlock.extend_from_slice(&redeem);

    let mut lock = vec![0xa9u8, 0x14u8];
    lock.extend_from_slice(&[0u8; 20]);
    lock.push(0x87u8);

    let tx = Transaction::test_v5(
        NetworkUpgrade::Nu5,
        vec![transparent::Input::PrevOut {
            outpoint: transparent::OutPoint {
                hash: transaction::Hash([0u8; 32]),
                index: 0,
            },
            unlock_script: transparent::Script::new(&unlock),
            sequence: u32::MAX,
        }],
        vec![transparent::Output {
            value: zebra_chain::amount::Amount::try_from(1_000_000)?,
            lock_script: transparent::Script::new(&[0x51]),
        }],
        LockTime::unlocked(),
        Height(0),
    );
    let spent = transparent::Output {
        value: zebra_chain::amount::Amount::try_from(1_000_000)?,
        lock_script: transparent::Script::new(&lock),
    };

    // Accurate mode: 1. (Legacy mode would return 20.)
    assert_eq!(p2sh_sigop_count(&tx, std::slice::from_ref(&spent)), 1);
    Ok(())
}

fn poc_p2sh_1_of_1_multisig_scripts() -> (transparent::Script, transparent::Script) {
    const OP_1: u8 = 0x51;
    const OP_HASH160: u8 = 0xa9;
    const OP_EQUAL: u8 = 0x87;
    const OP_CHECKMULTISIG: u8 = 0xae;

    // Redeem script:
    //   OP_1 <33-byte compressed pubkey> OP_1 OP_CHECKMULTISIG
    //
    // zcashd's P2SH path calls GetSigOpCount(true), so this counts as 1 sigop.
    // Zebra's vulnerable path calls legacy_sigop_count_script -> GetSigOpCount(false),
    // so this counts as 20 sigops.
    let pubkey = [0x02u8; 33];

    let mut redeem_script = Vec::with_capacity(37);
    redeem_script.push(OP_1);
    redeem_script.push(0x21); // push 33-byte pubkey
    redeem_script.extend_from_slice(&pubkey);
    redeem_script.push(OP_1);
    redeem_script.push(OP_CHECKMULTISIG);
    assert_eq!(redeem_script.len(), 37);

    // scriptSig: push redeem_script as the final push.
    // The actual HASH160 match/signature validity is irrelevant for this accounting PoC;
    // p2sh_sigop_count only checks the spent output is P2SH-shaped and extracts the last push.
    let mut unlock_bytes = Vec::with_capacity(1 + redeem_script.len());
    unlock_bytes.push(redeem_script.len() as u8);
    unlock_bytes.extend_from_slice(&redeem_script);
    let unlock_script = transparent::Script::new(&unlock_bytes);

    // P2SH scriptPubKey shape:
    //   OP_HASH160 <20-byte hash> OP_EQUAL
    //
    // The hash value is intentionally dummy. p2sh_sigop_count only needs IsPayToScriptHash shape.
    let mut lock_bytes = Vec::with_capacity(23);
    lock_bytes.push(OP_HASH160);
    lock_bytes.push(0x14);
    lock_bytes.extend_from_slice(&[0u8; 20]);
    lock_bytes.push(OP_EQUAL);
    let lock_script = transparent::Script::new(&lock_bytes);

    (unlock_script, lock_script)
}

#[test]
fn poc_p2sh_accurate_multisig_should_count_one_not_twenty() -> Result<()> {
    let _init_guard = zebra_test::init();

    let (unlock_script, lock_script) = poc_p2sh_1_of_1_multisig_scripts();

    let input = transparent::Input::PrevOut {
        outpoint: transparent::OutPoint {
            hash: zebra_chain::transaction::Hash([0u8; 32]),
            index: 0,
        },
        unlock_script,
        sequence: u32::MAX,
    };

    let spent_output = transparent::Output {
        value: zebra_chain::amount::Amount::try_from(1_000_000)?,
        lock_script,
    };

    let tx = Transaction::test_v5(
        NetworkUpgrade::Nu5,
        vec![input],
        vec![transparent::Output {
            value: zebra_chain::amount::Amount::try_from(1_000_000)?,
            lock_script: transparent::Script::new(&[0x51]), // OP_TRUE dummy output
        }],
        LockTime::unlocked(),
        Height(0),
    );

    let zebra_count = p2sh_sigop_count(&tx, std::slice::from_ref(&spent_output));

    assert_eq!(
        zebra_count, 1,
        "P2SH OP_1 <pubkey> OP_1 OP_CHECKMULTISIG must use accurate sigop mode"
    );

    Ok(())
}

#[test]
fn poc_p2sh_1001_accurate_multisigs_should_stay_below_block_sigop_limit() -> Result<()> {
    let _init_guard = zebra_test::init();

    const SPENDS: usize = 1_001;

    let (unlock_script, lock_script) = poc_p2sh_1_of_1_multisig_scripts();

    let inputs: Vec<_> = (0..SPENDS)
        .map(|i| {
            let mut hash = [0u8; 32];
            hash[..8].copy_from_slice(&(i as u64).to_le_bytes());

            transparent::Input::PrevOut {
                outpoint: transparent::OutPoint {
                    hash: zebra_chain::transaction::Hash(hash),
                    index: 0,
                },
                unlock_script: unlock_script.clone(),
                sequence: u32::MAX,
            }
        })
        .collect();

    let spent_output = transparent::Output {
        value: zebra_chain::amount::Amount::try_from(1_000_000)?,
        lock_script,
    };

    let spent_outputs = vec![spent_output; SPENDS];

    let tx = Transaction::test_v5(
        NetworkUpgrade::Nu5,
        inputs,
        vec![transparent::Output {
            value: zebra_chain::amount::Amount::try_from(1_000_000)?,
            lock_script: transparent::Script::new(&[0x51]), // OP_TRUE dummy output
        }],
        LockTime::unlocked(),
        Height(0),
    );

    let zebra_count = p2sh_sigop_count(&tx, &spent_outputs);
    let zcashd_accurate_count = SPENDS as u32;

    assert_eq!(
        zebra_count, zcashd_accurate_count,
        "Zebra should count each accurate 1-of-1 P2SH multisig spend as 1 sigop, not 20"
    );

    assert!(
        zebra_count <= 20_000,
        "A zcashd-valid block-level sigop total should not cross Zebra's MAX_BLOCK_SIGOPS"
    );

    Ok(())
}

/// Checks each `GetOp` rule that zcashd's `CScript::GetSigOpCount(false)` depends on.
#[test]
fn legacy_sigop_count_follows_zcashd_get_op() {
    let push = |prefix: &[u8], len: usize| [prefix, &vec![0xac; len], &[0xac]].concat();
    let cases: Vec<(&str, Vec<u8>, u32)> = vec![
        ("empty", vec![], 0),
        ("CHECKSIG", vec![0xac], 1),
        ("CHECKSIGVERIFY", vec![0xad], 1),
        ("CHECKMULTISIG", vec![0xae], 20),
        ("CHECKMULTISIGVERIFY", vec![0xaf], 20),
        ("legacy mode ignores OP_N", vec![0x52, 0xae], 20),
        ("direct push payload", push(&[0x4b], 75), 1),
        ("PUSHDATA1 payload", push(&[0x4c, 0xff], 255), 1),
        (
            "PUSHDATA2 520-byte payload",
            push(&[0x4d, 0x08, 0x02], 520),
            1,
        ),
        (
            "PUSHDATA2 521-byte payload",
            push(&[0x4d, 0x09, 0x02], 521),
            1,
        ),
        (
            "PUSHDATA4 payload",
            push(&[0x4e, 0x00, 0x01, 0x00, 0x00], 256),
            1,
        ),
        ("truncated direct push", vec![0xac, 0x02, 0xac], 1),
        ("truncated PUSHDATA1 length", vec![0xac, 0x4c], 1),
        ("truncated PUSHDATA2 length", vec![0xac, 0x4d, 0x01], 1),
        (
            "truncated PUSHDATA4 length",
            vec![0xac, 0x4e, 0x00, 0x00, 0x00],
            1,
        ),
        (
            "PUSHDATA4 maximum length",
            vec![0xac, 0x4e, 0xff, 0xff, 0xff, 0xff, 0xac],
            1,
        ),
        ("disabled OP_CAT", vec![0x7e, 0xac], 1),
        ("OP_CODESEPARATOR", vec![0xab, 0xac], 1),
        (
            "reserved and invalid opcodes",
            vec![0x50, 0xba, 0xff, 0xac],
            1,
        ),
    ];
    for (name, script, expected) in cases {
        assert_eq!(legacy_sigop_count(&script), expected, "{name}");
    }
}

/// Checks how `is_valid` reports a script that passes, one that runs to completion and leaves a
/// false value, and one that the interpreter aborts in each script component.
#[test]
fn is_valid_reports_the_failed_script_component() {
    use std::error::Error as _;

    use ripemd::{Digest as _, Ripemd160};
    use sha2::Sha256;
    use zcash_script::script::ComponentType;

    use crate::Error;

    let _init_guard = zebra_test::init();

    let verify = |unlock_script: &[u8], lock_script: &[u8]| {
        let tx = Transaction::test_v5(
            NetworkUpgrade::Nu5,
            vec![transparent::Input::PrevOut {
                outpoint: transparent::OutPoint {
                    hash: transaction::Hash([0u8; 32]),
                    index: 0,
                },
                unlock_script: transparent::Script::new(unlock_script),
                sequence: u32::MAX,
            }],
            vec![Output {
                value: 1u64.try_into().expect("valid amount"),
                lock_script: transparent::Script::new(&[0x00]),
            }],
            LockTime::unlocked(),
            block::Height(0),
        );
        let previous_output = Output {
            value: 1u64.try_into().expect("valid amount"),
            lock_script: transparent::Script::new(lock_script),
        };

        super::CachedFfiTransaction::new(
            Arc::new(tx),
            Arc::new(vec![previous_output]),
            NetworkUpgrade::Nu5,
        )
        .expect("network upgrade should be valid for v5 tx")
        .is_valid(0)
    };

    const OP_0: u8 = 0x00;
    const OP_1: u8 = 0x51;
    const OP_RETURN: u8 = 0x6a;

    assert_eq!(verify(&[], &[OP_1]), Ok(()));
    assert_eq!(verify(&[], &[OP_0]), Err(Error::ScriptInvalid));
    assert!(matches!(
        verify(&[], &[OP_RETURN]),
        Err(Error::Interpreter {
            component: ComponentType::PubKey,
            ..
        })
    ));
    assert!(matches!(
        verify(&[OP_RETURN], &[OP_1]),
        Err(Error::Interpreter {
            component: ComponentType::Sig,
            ..
        })
    ));

    // A P2SH spend of `redeem_script`: the unlock script pushes the one-byte redeem script, and
    // the lock script is `OP_HASH160 <script hash> OP_EQUAL`.
    let verify_p2sh = |redeem_script: u8| {
        let script_hash: [u8; 20] = Ripemd160::digest(Sha256::digest([redeem_script])).into();
        let lock_script = [&[0xa9, 0x14][..], &script_hash, &[0x87]].concat();
        verify(&[0x01, redeem_script], &lock_script)
    };

    assert_eq!(verify_p2sh(OP_1), Ok(()));
    assert_eq!(verify_p2sh(OP_0), Err(Error::ScriptInvalid));
    let redeem_error = verify_p2sh(OP_RETURN).expect_err("OP_RETURN aborts the redeem script");
    assert!(matches!(
        redeem_error,
        Error::Interpreter {
            component: ComponentType::Redeem,
            ..
        }
    ));

    // The interpreter error is both part of the message and the source of the error.
    let Error::Interpreter { error, .. } = &redeem_error else {
        unreachable!("checked above");
    };
    assert!(redeem_error.to_string().contains(&error.to_string()));
    assert_eq!(
        redeem_error.source().map(ToString::to_string),
        Some(error.to_string())
    );
}
