//! Tests for V7 transactions that spend post-quantum (PQ) coins ([ZIP 248]).
//!
//! [ZIP 248]: https://zips.z.cash/zip-0248

use std::sync::Arc;

use secp256k1::{Message, SecretKey};
use zcash_primitives::transaction::{Authorized, TransactionData};
use zcash_protocol::{consensus::BranchId, value::Zatoshis};
use zcash_script::script;
use zcash_transparent::{
    address::Script,
    bundle::{self, OutPoint, PqFormat, PqScheme, TxIn, TxOut},
};
use zebra_chain::{
    parameters::NetworkUpgrade,
    serialization::ZcashDeserializeInto,
    transaction::{self, HashType, SigHasher, Transaction},
    transparent,
};

use crate::{CachedFfiTransaction, Error};

const OP_CHECKSIG: u8 = 0xac;

/// The value of the legacy output that a [`pq_spend`] spends.
const SPENT_VALUE: u64 = 10_000;

/// The value of the output that a [`pq_spend`] creates.
const OUTPUT_VALUE: u64 = 1;

/// Returns a PQ coin of `value` zatoshis, locked to a Bonsai commitment made of `commitment`.
fn pq_coin(value: u64, commitment: u8) -> transparent::PqOutput {
    transparent::PqOutput::new(
        value.try_into().expect("a small valid amount"),
        transparent::PqLock {
            format: PqFormat::ZERO,
            scheme: PqScheme::BONSAI,
            commitment: [commitment; 32],
        },
    )
}

/// Returns a V7 transaction with one legacy input, which has `unlock_script`, one legacy output,
/// and one PQ input with an empty unlock script for each coin in `pq_coins`.
///
/// The transaction pays the rest of the value that it spends as its fee.
fn pq_spend(unlock_script: &[u8], pq_coins: &[transparent::PqOutput]) -> Transaction {
    let pq_inputs: Vec<_> = (2..)
        .zip(pq_coins)
        .map(|(byte, _coin)| transparent::PqInput {
            outpoint: transparent::OutPoint {
                hash: transaction::Hash([byte; 32]),
                index: 0,
            },
            sequence: u32::MAX,
            unlock_script: transparent::Script::new(&[]),
        })
        .collect();
    let bundle = bundle::Bundle {
        vin: vec![TxIn::from_parts(
            OutPoint::new([1; 32], 0),
            Script(script::Code(unlock_script.to_vec())),
            u32::MAX,
        )],
        vout: vec![TxOut::new(
            Zatoshis::const_from_u64(OUTPUT_VALUE),
            Script(script::Code(vec![0x00])),
        )],
        pq_vin: pq_inputs.iter().map(Into::into).collect(),
        pq_vout: Vec::new(),
        authorization: bundle::Authorized,
    };

    // A V7 transaction states the value that leaves the transparent pool, which is its fee.
    let pq_value: u64 = pq_coins.iter().map(|coin| u64::from(coin.value())).sum();
    let fee = Zatoshis::from_u64(SPENT_VALUE + pq_value - OUTPUT_VALUE).expect("a valid amount");
    let data = TransactionData::<Authorized>::from_parts_v7_balanced(
        BranchId::Nu8,
        0,
        10.into(),
        fee.into(),
        Some(bundle),
        None,
        None,
        None,
    )
    .expect("the fee is a valid amount");
    data.check_v7_consensus_rules()
        .expect("the transaction follows the V7 rules that need no chain state");

    let mut bytes = Vec::new();
    data.freeze()
        .expect("the transaction has a valid format")
        .write(&mut bytes)
        .expect("writing to a vector does not fail");

    bytes
        .zcash_deserialize_into()
        .expect("Zebra reads a transaction that zcash_primitives wrote")
}

/// Returns the legacy output that a [`pq_spend`] spends, locked by `lock_script`.
fn previous_outputs(lock_script: &[u8]) -> Arc<Vec<transparent::Output>> {
    Arc::new(vec![transparent::Output {
        value: SPENT_VALUE.try_into().expect("a small valid amount"),
        lock_script: transparent::Script::new(lock_script),
    }])
}

/// A legacy signature of a V7 transaction commits to each PQ coin that the transaction spends.
/// The transparent delta pins only the total value of the PQ coins. A signer that sees another
/// split of that total signs another digest, so its signature fails against the real coins.
#[test]
fn a_v7_legacy_signature_commits_to_the_spent_pq_coins() {
    let _init_guard = zebra_test::init();

    let key = SecretKey::from_secret_bytes([0xcd; 32]).expect("a valid secret key");
    let public_key = secp256k1::PublicKey::from_secret_key(&key).serialize();
    // Pay to public key: <public key> OP_CHECKSIG.
    let lock_script = [&[33][..], &public_key, &[OP_CHECKSIG]].concat();

    let coins = [pq_coin(4000, 5), pq_coin(1000, 6)];
    let other_split = [pq_coin(1000, 5), pq_coin(4000, 6)];

    // The legacy input signs with `SIGHASH_ALL`, for the PQ coins that the signer sees.
    let sign = |seen_coins: &[transparent::PqOutput]| {
        let sighash = SigHasher::new(
            &pq_spend(&[], seen_coins),
            NetworkUpgrade::Nu8,
            previous_outputs(&lock_script),
            Arc::new(seen_coins.to_vec()),
        )
        .expect("the transaction has the NU8 branch ID, a spent output and its PQ coins")
        .sighash(HashType::ALL, Some((0, lock_script.clone())));
        let signature =
            secp256k1::ecdsa::sign(Message::from_digest(sighash.0), &key).serialize_der();
        let mut push = vec![u8::try_from(signature.len() + 1).expect("a short signature")];
        push.extend_from_slice(&signature);
        push.push(0x01);

        Arc::new(pq_spend(&push, seen_coins))
    };
    let is_valid = |tx: Arc<Transaction>| {
        CachedFfiTransaction::new(
            tx,
            previous_outputs(&lock_script),
            Arc::new(coins.to_vec()),
            NetworkUpgrade::Nu8,
        )
        .expect("the transaction has the NU8 branch ID, a spent output and its PQ coins")
        .is_valid(0)
    };

    // Both splits have the same total, so the transaction has the same ID.
    assert_eq!(sign(&coins).hash(), sign(&other_split).hash());
    assert_eq!(is_valid(sign(&coins)), Ok(()));
    assert_eq!(
        is_valid(sign(&other_split)),
        Err(Error::ScriptInvalid),
        "the signature commits to the value of each PQ coin",
    );
}

/// The legacy constructor has no PQ coins, so it rejects a transaction that spends one.
#[test]
fn legacy_constructor_rejects_a_transaction_that_spends_a_pq_coin() {
    let _init_guard = zebra_test::init();

    let lock_script = [0x51];
    let new_legacy = |pq_coins: &[transparent::PqOutput]| {
        CachedFfiTransaction::new_legacy(
            Arc::new(pq_spend(&[], pq_coins)),
            previous_outputs(&lock_script),
            NetworkUpgrade::Nu8,
        )
    };

    assert!(new_legacy(&[]).is_ok());
    assert_eq!(
        new_legacy(&[pq_coin(1000, 5)]).err(),
        Some(Error::PqCoinsMissing)
    );
}

/// The script cache remembers a valid input under the context digest. The digest commits to the
/// PQ coins, because the signature of a legacy input commits to them.
#[test]
fn the_context_digest_commits_to_the_spent_pq_coins() {
    let _init_guard = zebra_test::init();

    let coins = [pq_coin(4000, 5), pq_coin(1000, 6)];
    let context_digest = |coins: &[transparent::PqOutput]| {
        CachedFfiTransaction::new(
            Arc::new(pq_spend(&[], coins)),
            previous_outputs(&[0x51]),
            Arc::new(coins.to_vec()),
            NetworkUpgrade::Nu8,
        )
        .expect("the transaction has the NU8 branch ID, a spent output and its PQ coins")
        .context_digest()
        .expect("the transaction has a legacy input and its spent output")
    };

    let digest = context_digest(&coins);
    for other_coins in [
        [pq_coin(1000, 5), pq_coin(4000, 6)],
        [pq_coin(4000, 7), pq_coin(1000, 6)],
        [pq_coin(1000, 6), pq_coin(4000, 5)],
    ] {
        assert_ne!(context_digest(&other_coins), digest);
    }
}
