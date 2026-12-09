//! Tests for V7 transactions that spend post-quantum (PQ) coins ([ZIP 248]).
//!
//! [ZIP 248]: https://zips.z.cash/zip-0248

use std::sync::{Arc, LazyLock};

use secp256k1::{Message, SecretKey};
use sha2::{Digest as _, Sha256};
use zcash_primitives::transaction::{Authorized, TransactionData};
use zcash_protocol::{consensus::BranchId, value::Zatoshis};
use zcash_script::{
    interpreter,
    pq::{
        self, MAX_ARGUMENT_BYTES, MAX_BODY_BYTES, MAX_INPUT_CHECKS, MAX_INPUT_SCRIPT_BYTES,
        MAX_STACK_BYTES, OP_CHECKPQSIG, OP_CHECKPQSIGADD, OP_CHECKPQSIGVERIFY, SIGHASH_ALL,
    },
    script,
};
use zcash_transparent::{
    address::Script,
    bundle::{self, OutPoint, TxIn, TxOut},
};
use zebra_chain::{
    block::Height,
    parameters::{testnet::ConfiguredActivationHeights, Network, NetworkKind, NetworkUpgrade},
    serialization::ZcashDeserializeInto,
    transaction::{
        self,
        test_signing_pq::{minimal_push, pq_unlock_script},
        HashType, LockTime, PqSigningKey, SigHasher, Transaction,
    },
    transparent::{self, PqFormat, PqScheme},
};

use crate::{pq_input_sigop_count, CachedFfiTransaction, Error};

const OP_CHECKSIG: u8 = 0xac;

/// The value of the legacy output that a [`pq_spend`] spends.
const SPENT_VALUE: u64 = 10_000;

/// The value of the output that a [`pq_spend`] creates.
const OUTPUT_VALUE: u64 = 1;

/// Pairs `coins` with the outpoints that the PQ inputs of `tx` spend, in PQ input order.
fn with_outpoints(
    tx: &Transaction,
    coins: &[transparent::PqOutput],
) -> Arc<Vec<(transparent::OutPoint, transparent::PqOutput)>> {
    Arc::new(tx.pq_spent_outpoints().zip(coins.iter().copied()).collect())
}

/// Returns the Regtest network that the PQ tests verify on, with NU8 active from height 1.
fn regtest() -> Network {
    Network::new_regtest(
        ConfiguredActivationHeights {
            nu8: Some(1),
            ..Default::default()
        }
        .into(),
    )
}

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
    let legacy_prevout = OutPoint::new([1; 32], 0);
    let bundle = bundle::Bundle::from_parts(
        vec![TxIn::from_parts(
            legacy_prevout.clone(),
            Script(script::Code(unlock_script.to_vec())),
            u32::MAX,
        )],
        vec![TxOut::new(
            Zatoshis::const_from_u64(OUTPUT_VALUE),
            Script(script::Code(vec![0x00])),
        )],
        pq_inputs
            .iter()
            .map(|input| input.try_into().expect("not the null outpoint"))
            .collect(),
        Vec::new(),
        bundle::Authorized,
    );

    // A V7 transaction states the value that leaves the transparent pool, which is its fee.
    let pq_value: u64 = pq_coins.iter().map(|coin| u64::from(coin.value())).sum();
    let fee = Zatoshis::from_u64(SPENT_VALUE + pq_value - OUTPUT_VALUE).expect("a valid amount");
    let prevout_value = |prevout: &OutPoint| {
        if *prevout == legacy_prevout {
            return Some(Zatoshis::const_from_u64(SPENT_VALUE));
        }
        pq_inputs
            .iter()
            .zip(pq_coins)
            .find(|(input, _coin)| input.outpoint.hash.0 == *prevout.hash())
            .map(|(_input, coin)| Zatoshis::from_u64(coin.value().into()).expect("a valid amount"))
    };
    let data = TransactionData::<Authorized>::from_parts_v7_balanced(
        BranchId::Nu8,
        0,
        10.into(),
        fee.into(),
        prevout_value,
        Zatoshis::ZERO,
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
        let unsigned = pq_spend(&[], seen_coins);
        let sighash = SigHasher::new(
            &unsigned,
            NetworkUpgrade::Nu8,
            previous_outputs(&lock_script),
            with_outpoints(&unsigned, seen_coins),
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
        let coins = with_outpoints(&tx, &coins);
        CachedFfiTransaction::new(
            tx,
            previous_outputs(&lock_script),
            coins,
            &regtest(),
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
        let tx = Arc::new(pq_spend(&[], coins));
        CachedFfiTransaction::new(
            tx.clone(),
            previous_outputs(&[0x51]),
            with_outpoints(&tx, coins),
            &regtest(),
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

/// The PQ context digest commits to the input kind and the network, so the script cache never
/// reuses the result of a legacy input for a PQ input, or a PQ result from another network.
#[test]
fn the_pq_context_digest_commits_to_the_input_kind_and_the_network() {
    let _init_guard = zebra_test::init();

    let coins = [pq_coin(4000, 5)];
    let cached = |network: &Network| {
        let tx = Arc::new(pq_spend(&[], &coins));
        CachedFfiTransaction::new(
            tx.clone(),
            previous_outputs(&[0x51]),
            with_outpoints(&tx, &coins),
            network,
            NetworkUpgrade::Nu8,
        )
        .expect("the transaction has the NU8 branch ID, a spent output and its PQ coins")
    };

    let regtest = cached(&regtest());
    let pq_digest = regtest
        .pq_context_digest()
        .expect("the transaction has a PQ input and its coin");
    assert_ne!(regtest.context_digest(), Some(pq_digest));
    assert_ne!(
        cached(&Network::Mainnet).pq_context_digest(),
        Some(pq_digest)
    );
    // Legacy inputs do not sign for a network.
    assert_eq!(
        cached(&Network::Mainnet).context_digest(),
        regtest.context_digest()
    );

    let no_pq_inputs = CachedFfiTransaction::new_legacy(
        Arc::new(pq_spend(&[], &[])),
        previous_outputs(&[0x51]),
        NetworkUpgrade::Nu8,
    )
    .expect("the transaction has the NU8 branch ID and a spent output");
    assert_eq!(no_pq_inputs.pq_context_digest(), None);
}

/// Bonsai keys that sign the PQ inputs of the tests. Making a key takes a while, so the tests
/// share them.
static KEY1: LazyLock<PqSigningKey> =
    LazyLock::new(|| PqSigningKey::from_seed(&[0x11; PqSigningKey::SEED_BYTES]));
static KEY2: LazyLock<PqSigningKey> =
    LazyLock::new(|| PqSigningKey::from_seed(&[0x22; PqSigningKey::SEED_BYTES]));
static KEY3: LazyLock<PqSigningKey> =
    LazyLock::new(|| PqSigningKey::from_seed(&[0x33; PqSigningKey::SEED_BYTES]));

const OP_0: u8 = 0x00;
const OP_1: u8 = 0x51;
const OP_2: u8 = 0x52;
const OP_5: u8 = 0x55;
const OP_NOP: u8 = 0x61;
const OP_IF: u8 = 0x63;
const OP_NOTIF: u8 = 0x64;
const OP_ENDIF: u8 = 0x68;
const OP_RETURN: u8 = 0x6a;
const OP_TOALTSTACK: u8 = 0x6b;
const OP_FROMALTSTACK: u8 = 0x6c;
const OP_2DROP: u8 = 0x6d;
const OP_2DUP: u8 = 0x6e;
const OP_3DUP: u8 = 0x6f;
const OP_2OVER: u8 = 0x70;
const OP_IFDUP: u8 = 0x73;
const OP_DROP: u8 = 0x75;
const OP_DUP: u8 = 0x76;
const OP_OVER: u8 = 0x78;
const OP_PICK: u8 = 0x79;
const OP_TUCK: u8 = 0x7d;
const OP_SIZE: u8 = 0x82;
const OP_EQUALVERIFY: u8 = 0x88;
const OP_NUMEQUAL: u8 = 0x9c;
const OP_RIPEMD160: u8 = 0xa6;
const OP_SHA1: u8 = 0xa7;
const OP_SHA256: u8 = 0xa8;
const OP_HASH160: u8 = 0xa9;
const OP_CHECKLOCKTIMEVERIFY: u8 = 0xb1;

/// Returns the commitment of a PQ coin to the body `bytes`.
fn commitment_to(bytes: &[u8]) -> [u8; 32] {
    transparent::pq_commitment(bytes)
}

/// Returns the SHA-256 hash of `bytes`, which `OP_SHA256` computes.
fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Returns the 10,000-zatoshi coin that a [`pq_only_spend`] spends, locked to `commitment`.
fn bonsai_coin(commitment: [u8; 32]) -> transparent::PqOutput {
    transparent::PqOutput::new(
        10_000.try_into().expect("a small valid amount"),
        transparent::PqLock {
            format: PqFormat::ZERO,
            scheme: PqScheme::BONSAI,
            commitment,
        },
    )
}

/// Returns a V7 transaction with one legacy output and one PQ input, which has `unlock_script`
/// and `sequence`, and spends a [`bonsai_coin`].
fn pq_only_spend(unlock_script: &[u8], lock_time: LockTime, sequence: u32) -> Transaction {
    Transaction::test_v7(
        Vec::new(),
        vec![transparent::Output::new(
            9_000.try_into().expect("a small valid amount"),
            transparent::Script::new(&[OP_1]),
        )],
        vec![transparent::PqInput {
            outpoint: transparent::OutPoint {
                hash: transaction::Hash([0x5a; 32]),
                index: 0,
            },
            sequence,
            unlock_script: transparent::Script::new(unlock_script),
        }],
        Vec::new(),
        lock_time,
        Height(100),
    )
}

/// Returns the message that the PQ input of a [`pq_only_spend`] of a coin locked to
/// `commitment` signs on a network of `network` kind.
fn pq_message(
    commitment: [u8; 32],
    lock_time: LockTime,
    sequence: u32,
    network: NetworkKind,
) -> Vec<u8> {
    // The message does not depend on the unlock script, so the input can be signed before it
    // has one.
    let unsigned = pq_only_spend(&[], lock_time, sequence);
    SigHasher::new(
        &unsigned,
        NetworkUpgrade::Nu8,
        Arc::new(Vec::new()),
        with_outpoints(&unsigned, &[bonsai_coin(commitment)]),
    )
    .expect("the transaction has the NU8 branch ID and its PQ coin")
    .pq_signed_message(network, 0)
    .expect("the transaction has a PQ input")
}

/// Returns the signature of `key` for the PQ input of an unlocked [`pq_only_spend`] of a coin
/// locked to `commitment`, on a network of `network` kind, ending with `hash_type`.
fn sign_for(
    key: &PqSigningKey,
    commitment: [u8; 32],
    network: NetworkKind,
    hash_type: u8,
) -> Vec<u8> {
    let mut signature = key.sign(&pq_message(
        commitment,
        LockTime::unlocked(),
        u32::MAX,
        network,
    ));
    *signature
        .last_mut()
        .expect("a signature ends with its hash type") = hash_type;
    signature
}

/// Returns the unlock script that pushes `arguments`, then `body`.
fn input_script(arguments: &[Vec<u8>], body: &[u8]) -> Vec<u8> {
    let arguments: Vec<&[u8]> = arguments.iter().map(Vec::as_slice).collect();
    pq_unlock_script(&arguments, body).as_raw_bytes().to_vec()
}

/// Returns the verification of the PQ input of a [`pq_only_spend`] with `unlock_script`, which
/// spends a coin locked to `commitment`, on Regtest.
fn eval_raw(
    unlock_script: &[u8],
    commitment: [u8; 32],
    lock_time: LockTime,
    sequence: u32,
) -> Result<(), Error> {
    let tx = Arc::new(pq_only_spend(unlock_script, lock_time, sequence));
    CachedFfiTransaction::new(
        tx.clone(),
        Arc::new(Vec::new()),
        with_outpoints(&tx, &[bonsai_coin(commitment)]),
        &regtest(),
        NetworkUpgrade::Nu8,
    )?
    .is_valid_pq(0)
}

/// Returns the verification of an unlocked PQ input that pushes `arguments`, then reveals
/// `body`.
fn eval(arguments: &[Vec<u8>], body: &[u8]) -> Result<(), Error> {
    eval_raw(
        &input_script(arguments, body),
        commitment_to(body),
        LockTime::unlocked(),
        u32::MAX,
    )
}

/// Returns the body `<public_key> OP_CHECKPQSIG`.
fn single_key_body(public_key: &[u8]) -> Vec<u8> {
    [minimal_push(public_key), vec![OP_CHECKPQSIG]].concat()
}

/// Returns whether `result` is a failure of the PQ script rules.
fn is_pq_error(result: &Result<(), Error>) -> bool {
    matches!(result, Err(Error::Pq(_)))
}

/// Returns whether `result` is a spend that runs more signature checks than it pays for.
fn is_over_budget(result: &Result<(), Error>) -> bool {
    matches!(
        result,
        Err(Error::Pq(pq::Error::Script(script::Error::Interpreter(
            _,
            interpreter::Error::PqCheckBudget
        ))))
    )
}

/// The signature checking opcodes accept a valid Regtest signature. A non-empty bad signature
/// aborts the spend under each of them: another key, a flipped bit, a short signature, another
/// hash type, or another network. An empty signature declines to sign, and a key of another
/// length aborts even then. The body must match the commitment exactly, and
/// `OP_CHECKPQSIGADD` reads and writes minimal numbers.
#[test]
fn pq_signature_opcodes_and_domain_conformance_through_is_valid_pq() {
    let _init_guard = zebra_test::init();

    let pk1 = KEY1.public_key();
    let checksig_body = single_key_body(&pk1);
    let verify_body = [minimal_push(&pk1), vec![OP_CHECKPQSIGVERIFY, OP_1]].concat();
    let add_body = [
        vec![OP_0],
        minimal_push(&pk1),
        vec![OP_CHECKPQSIGADD, OP_1, OP_NUMEQUAL],
    ]
    .concat();

    for (opcode, body) in [
        ("OP_CHECKPQSIG", &checksig_body),
        ("OP_CHECKPQSIGVERIFY", &verify_body),
        ("OP_CHECKPQSIGADD", &add_body),
    ] {
        let commitment = commitment_to(body);
        let sign = |key: &PqSigningKey, network: NetworkKind, hash_type: u8| {
            sign_for(key, commitment, network, hash_type)
        };
        let eval_signature = |signature: Vec<u8>| {
            eval_raw(
                &input_script(&[signature], body),
                commitment,
                LockTime::unlocked(),
                u32::MAX,
            )
        };

        let good = sign(&KEY1, NetworkKind::Regtest, SIGHASH_ALL);
        assert_eq!(eval_signature(good.clone()), Ok(()), "{opcode}");

        let mut flipped = good;
        flipped[100] ^= 0x01;
        for (name, signature) in [
            (
                "another key",
                sign(&KEY2, NetworkKind::Regtest, SIGHASH_ALL),
            ),
            ("a flipped bit", flipped),
            (
                "a short signature",
                [
                    vec![1; zpq_blake2_160::SIGNATURE_BYTES - 1],
                    vec![SIGHASH_ALL],
                ]
                .concat(),
            ),
            ("hash type 0x00", sign(&KEY1, NetworkKind::Regtest, 0x00)),
            ("hash type 0xff", sign(&KEY1, NetworkKind::Regtest, 0xff)),
            (
                "a Mainnet signature",
                sign(&KEY1, NetworkKind::Mainnet, SIGHASH_ALL),
            ),
            (
                "a Testnet signature",
                sign(&KEY1, NetworkKind::Testnet, SIGHASH_ALL),
            ),
        ] {
            let result = eval_signature(signature);
            assert!(is_pq_error(&result), "{opcode} accepts {name}: {result:?}");
        }
        for hash_type in [0x02, 0x81] {
            assert_eq!(
                eval_signature(sign(&KEY1, NetworkKind::Regtest, hash_type)),
                Err(Error::SighashTypeNotAll),
                "{opcode} with hash type {hash_type:#04x}",
            );
        }
    }

    // An empty signature declines to sign: `OP_CHECKPQSIG` pushes false, `OP_CHECKPQSIGVERIFY`
    // aborts, and `OP_CHECKPQSIGADD` keeps its count.
    let pushes_false = [
        minimal_push(&pk1),
        vec![OP_CHECKPQSIG, OP_0, OP_EQUALVERIFY, OP_1],
    ]
    .concat();
    assert_eq!(eval(&[vec![]], &pushes_false), Ok(()));
    assert_eq!(eval(&[vec![]], &checksig_body), Err(Error::ScriptInvalid));
    assert!(is_pq_error(&eval(&[vec![]], &verify_body)));
    let keeps_count = [
        vec![OP_5],
        minimal_push(&pk1),
        vec![OP_CHECKPQSIGADD, OP_5, OP_EQUALVERIFY, OP_1],
    ]
    .concat();
    assert_eq!(eval(&[vec![]], &keeps_count), Ok(()));

    // A key of another length than 40 bytes aborts, even with an empty signature.
    for len in [0, 1, 39, 41] {
        let body = [
            minimal_push(&vec![1; len]),
            vec![OP_CHECKPQSIG, OP_DROP, OP_1],
        ]
        .concat();
        let result = eval(&[vec![]], &body);
        assert!(is_pq_error(&result), "a {len}-byte key: {result:?}");
    }

    // The commitment is the personalized BLAKE2b-256 hash of the body alone.
    let commitment = commitment_to(&checksig_body);
    let unlock_script = input_script(
        &[sign_for(
            &KEY1,
            commitment,
            NetworkKind::Regtest,
            SIGHASH_ALL,
        )],
        &checksig_body,
    );
    let mut flipped = commitment;
    flipped[0] ^= 0x01;
    let length_prefixed = commitment_to(
        &[
            &[u8::try_from(checksig_body.len()).expect("a short body")][..],
            &checksig_body,
        ]
        .concat(),
    );
    // Nor is it the plain SHA-256 hash of the body, as an earlier draft of ZIP 273 had it.
    for other in [
        flipped,
        length_prefixed,
        commitment_to(&commitment),
        sha256(&checksig_body),
    ] {
        assert_eq!(
            eval_raw(&unlock_script, other, LockTime::unlocked(), u32::MAX),
            Err(Error::PqCommitmentMismatch),
        );
    }

    // `OP_CHECKPQSIGADD` adds one to a minimal count of up to 4 bytes, and the sum may take 5.
    let adds_to = |sum: &[u8]| {
        [
            minimal_push(&pk1),
            vec![OP_CHECKPQSIGADD],
            minimal_push(sum),
            vec![OP_EQUALVERIFY, OP_1],
        ]
        .concat()
    };
    for (count, sum) in [
        (&[0x81][..], &[][..]),
        (&[], &[0x01]),
        (&[0x7f], &[0x80, 0x00]),
        (&[0xff, 0xff, 0xff, 0x7f], &[0x00, 0x00, 0x00, 0x80, 0x00]),
    ] {
        let body = adds_to(sum);
        let signature = sign_for(
            &KEY1,
            commitment_to(&body),
            NetworkKind::Regtest,
            SIGHASH_ALL,
        );
        assert_eq!(
            eval(&[signature, count.to_vec()], &body),
            Ok(()),
            "{count:02x?} + 1"
        );
    }
    let add_and_drop = [minimal_push(&pk1), vec![OP_CHECKPQSIGADD, OP_DROP, OP_1]].concat();
    for count in [&[0, 0, 0, 0, 1][..], &[0x00], &[0x01, 0x00], &[0x80]] {
        let result = eval(&[vec![], count.to_vec()], &add_and_drop);
        assert!(is_pq_error(&result), "count {count:02x?}: {result:?}");
    }
}

/// The PQ script rules bound the input pushes, the arguments, the body, the stacks and the
/// operations. They require a clean stack and minimal `OP_IF` arguments, refuse the legacy
/// signature opcodes and the disabled opcodes, and apply `OP_CHECKLOCKTIMEVERIFY`.
#[test]
fn pq_script_limits_and_opcode_conformance_through_is_valid_pq() {
    let _init_guard = zebra_test::init();

    // An input script must reveal a body. An empty body leaves its argument on the stack.
    let result = eval_raw(&[], commitment_to(&[]), LockTime::unlocked(), u32::MAX);
    assert!(is_pq_error(&result), "{result:?}");
    assert_eq!(eval(&[vec![1]], &[]), Ok(()));
    assert!(is_pq_error(&eval(&[], &[])));

    // An input script holds only minimal, complete pushes.
    let drop_body = [OP_DROP, OP_1];
    let drop_push = minimal_push(&drop_body);
    let drop_commitment = commitment_to(&drop_body);
    for bad_prefix in [
        vec![OP_DROP],
        // `OP_1` pushes 1.
        vec![0x01, 0x01],
        // A direct push takes up to 75 bytes.
        [&[0x4c, 75][..], &[0x55; 75]].concat(),
        // `OP_PUSHDATA1` takes up to 255 bytes.
        [&[0x4d, 0xff, 0x00][..], &[0x55; 255]].concat(),
    ] {
        let unlock_script = [bad_prefix, drop_push.clone()].concat();
        let result = eval_raw(
            &unlock_script,
            drop_commitment,
            LockTime::unlocked(),
            u32::MAX,
        );
        assert!(is_pq_error(&result), "{result:?}");
    }
    let truncated = eval_raw(
        &[0x4c, 0x05, 0xaa],
        drop_commitment,
        LockTime::unlocked(),
        u32::MAX,
    );
    assert!(is_pq_error(&truncated), "{truncated:?}");

    // An argument takes up to a signature and its hash type byte.
    assert_eq!(eval(&[vec![9; MAX_ARGUMENT_BYTES - 1]], &drop_body), Ok(()));
    assert_eq!(eval(&[vec![9; MAX_ARGUMENT_BYTES]], &drop_body), Ok(()));
    assert!(is_pq_error(&eval(
        &[vec![9; MAX_ARGUMENT_BYTES + 1]],
        &drop_body
    )));

    // A body takes up to 10,000 bytes.
    let sized_body = |total: usize| {
        let mut body = vec![OP_0, OP_IF];
        for _ in 0..19 {
            body.extend(minimal_push(&[0xee; 520]));
        }
        // Leave room for `OP_ENDIF OP_1`.
        let rest = total - body.len() - 2;
        body.extend(minimal_push(&vec![0xee; rest - 1]));
        body.extend([OP_ENDIF, OP_1]);
        assert_eq!(body.len(), total);
        body
    };
    assert_eq!(eval(&[], &sized_body(MAX_BODY_BYTES - 1)), Ok(()));
    assert_eq!(eval(&[], &sized_body(MAX_BODY_BYTES)), Ok(()));
    assert!(is_pq_error(&eval(&[], &sized_body(MAX_BODY_BYTES + 1))));

    // The stack ends with exactly one item. The alternate stack may keep items.
    assert!(is_pq_error(&eval(&[vec![1]], &[OP_DROP])));
    assert!(is_pq_error(&eval(&[], &[OP_1, OP_1])));
    assert_eq!(eval(&[], &[OP_1, OP_TOALTSTACK, OP_1]), Ok(()));

    // `OP_IF` and `OP_NOTIF` take only an empty argument or 1.
    for opcode in [OP_IF, OP_NOTIF] {
        let body = [opcode, OP_ENDIF, OP_1];
        assert_eq!(eval(&[vec![]], &body), Ok(()));
        assert_eq!(eval(&[vec![1]], &body), Ok(()));
        for other in [vec![0], vec![2], vec![0x80], vec![1, 0]] {
            assert!(is_pq_error(&eval(&[other], &body)));
        }
    }

    // An executed push of the body must be minimal and at most 520 bytes. A skipped push need
    // not be minimal, but it can't be longer.
    assert!(is_pq_error(&eval(&[], &[0x01, 0x01])));
    assert_eq!(
        eval(&[], &[OP_0, OP_IF, 0x4c, 0x01, 0x55, OP_ENDIF, OP_1]),
        Ok(())
    );
    assert_eq!(eval(&[], &minimal_push(&[0x55; 520])), Ok(()));
    assert!(is_pq_error(&eval(&[], &minimal_push(&[0x55; 521]))));
    assert!(is_pq_error(&eval(
        &[],
        &[
            &[OP_0, OP_IF][..],
            &minimal_push(&[0x55; 521]),
            &[OP_ENDIF, OP_1]
        ]
        .concat()
    )));

    // The legacy signature opcodes fail, executed or skipped, but a key may contain their bytes.
    for opcode in [0xac, 0xad, 0xae, 0xaf] {
        assert!(is_pq_error(&eval(&[], &[OP_1, opcode])));
        assert!(is_pq_error(&eval(
            &[],
            &[OP_0, OP_IF, opcode, OP_ENDIF, OP_1]
        )));
        let mut key = [0x42; 40];
        key[0] = opcode;
        assert_eq!(
            eval(&[], &[minimal_push(&key), vec![OP_DROP, OP_1]].concat()),
            Ok(())
        );
    }

    // The disabled opcodes, `OP_CODESEPARATOR` among them, and `OP_VERIF` fail even skipped.
    // `OP_RETURN` fails executed only, and the upgradable NOPs do nothing.
    for opcode in [0x65, 0x66, 0x7e, 0xab] {
        assert!(is_pq_error(&eval(
            &[],
            &[OP_0, OP_IF, opcode, OP_ENDIF, OP_1]
        )));
    }
    assert!(is_pq_error(&eval(&[], &[OP_1, OP_RETURN])));
    assert_eq!(eval(&[], &[OP_0, OP_IF, OP_RETURN, OP_ENDIF, OP_1]), Ok(()));
    for nop in [0xb0, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9] {
        assert_eq!(eval(&[], &[OP_1, nop]), Ok(()));
    }

    // A body runs at most 201 operations, and a skipped PQ checking opcode counts as one.
    assert_eq!(eval(&[], &[vec![OP_NOP; 201], vec![OP_1]].concat()), Ok(()));
    assert!(is_pq_error(&eval(
        &[],
        &[vec![OP_NOP; 202], vec![OP_1]].concat()
    )));
    let skipped_checks = |count| {
        [
            &[OP_0, OP_IF][..],
            &vec![OP_CHECKPQSIG; count],
            &[OP_ENDIF, OP_1],
        ]
        .concat()
    };
    assert_eq!(eval(&[], &skipped_checks(199)), Ok(()));
    assert!(is_pq_error(&eval(&[], &skipped_checks(200))));

    // A body can't copy, hash, compare or reorder an item longer than 520 bytes. The copy
    // opcodes other than `OP_DUP` and `OP_IFDUP` and the 160-bit hashes fail, executed or skipped.
    for opcode in [
        OP_2DUP,
        OP_3DUP,
        OP_OVER,
        OP_2OVER,
        OP_PICK,
        OP_TUCK,
        OP_RIPEMD160,
        OP_SHA1,
        OP_HASH160,
    ] {
        assert!(is_pq_error(&eval(&[], &[OP_1, opcode])), "{opcode:#x}");
        assert!(
            is_pq_error(&eval(&[], &[OP_0, OP_IF, opcode, OP_ENDIF, OP_1])),
            "{opcode:#x}"
        );
    }
    // `OP_DUP`, `OP_IFDUP` and `OP_SHA256` take an item of at most 520 bytes, which a signature
    // never is. `OP_SIZE` and the alternate stack can still handle a larger item.
    for body in [
        &[OP_DUP, OP_DROP][..],
        &[OP_IFDUP, OP_DROP],
        &[OP_SHA256, OP_DROP, OP_1],
    ] {
        assert_eq!(eval(&[vec![3; 520]], body), Ok(()), "{body:x?}");
        assert!(is_pq_error(&eval(&[vec![3; 521]], body)), "{body:x?}");
    }
    assert_eq!(
        eval(
            &[vec![3; MAX_ARGUMENT_BYTES]],
            &[OP_TOALTSTACK, OP_FROMALTSTACK, OP_SIZE, OP_DROP]
        ),
        Ok(())
    );
    // So the arguments and the copies a body can make stay far below the 1 MiB limit on both
    // stacks together.
    const _: () = assert!(MAX_INPUT_SCRIPT_BYTES + 1_000 * 520 < MAX_STACK_BYTES);

    // `OP_CHECKLOCKTIMEVERIFY` needs a lock time of the same kind and at least as late, and an
    // input that is not final.
    let after_50 = [
        minimal_push(&[50]),
        vec![OP_CHECKLOCKTIMEVERIFY, OP_DROP, OP_1],
    ]
    .concat();
    let unlock_script = input_script(&[], &after_50);
    let eval_after_50 = |lock_time, sequence| {
        eval_raw(
            &unlock_script,
            commitment_to(&after_50),
            lock_time,
            sequence,
        )
    };
    assert_eq!(eval_after_50(LockTime::Height(Height(50)), 0), Ok(()));
    for (lock_time, sequence) in [
        (LockTime::Height(Height(49)), 0),
        (LockTime::Height(Height(50)), u32::MAX),
        (LockTime::min_lock_time_timestamp(), 0),
    ] {
        let result = eval_after_50(lock_time, sequence);
        assert!(
            is_pq_error(&result),
            "{lock_time:?} with sequence {sequence}: {result:?}"
        );
    }
}

/// Each check of a non-empty signature costs 7,812 bytes of the input script, and an input
/// runs at most 20 of them. A 2-of-3 threshold accepts exactly two signatures.
#[test]
fn pq_check_budget_and_threshold_conformance_through_is_valid_pq() {
    let _init_guard = zebra_test::init();

    let pk1 = KEY1.public_key();

    // A body can't copy a signature, so each check takes its own signature push, which pays
    // for that check. A signature given twice runs two checks.
    let checks_twice = [
        minimal_push(&pk1),
        vec![OP_CHECKPQSIGVERIFY],
        single_key_body(&pk1),
    ]
    .concat();
    let commitment = commitment_to(&checks_twice);
    let signature = sign_for(&KEY1, commitment, NetworkKind::Regtest, SIGHASH_ALL);
    let unlock_script = input_script(&[signature.clone(), signature], &checks_twice);
    assert_eq!(
        eval_raw(&unlock_script, commitment, LockTime::unlocked(), u32::MAX),
        Ok(())
    );

    // An input runs at most 20 checks, whatever it pays for.
    for checks in [MAX_INPUT_CHECKS, MAX_INPUT_CHECKS + 1] {
        let mut body = Vec::new();
        for _ in 0..checks {
            body.extend(minimal_push(&pk1));
            body.push(OP_CHECKPQSIGVERIFY);
        }
        body.push(OP_1);
        let commitment = commitment_to(&body);
        let signature = sign_for(&KEY1, commitment, NetworkKind::Regtest, SIGHASH_ALL);
        let unlock_script = input_script(&vec![signature; checks], &body);
        let result = eval_raw(&unlock_script, commitment, LockTime::unlocked(), u32::MAX);
        if checks <= MAX_INPUT_CHECKS {
            assert_eq!(result, Ok(()), "{checks} checks");
        } else {
            assert!(is_over_budget(&result), "{checks} checks: {result:?}");
        }
    }

    // A 2-of-3 threshold accepts each pair of signers, and no other set.
    let keys = [&*KEY1, &*KEY2, &*KEY3];
    let mut threshold = single_key_body(&pk1);
    for key in &keys[1..] {
        threshold.extend(minimal_push(&key.public_key()));
        threshold.push(OP_CHECKPQSIGADD);
    }
    threshold.extend([OP_2, OP_NUMEQUAL]);
    let commitment = commitment_to(&threshold);
    let signatures = keys.map(|key| sign_for(key, commitment, NetworkKind::Regtest, SIGHASH_ALL));
    for signers in 0u8..8 {
        // The first key checks the top argument, so the arguments are in reverse key order.
        let arguments: Vec<_> = (0..3)
            .rev()
            .map(|key| {
                if signers & (1 << key) != 0 {
                    signatures[key].clone()
                } else {
                    Vec::new()
                }
            })
            .collect();
        let unlock_script = input_script(&arguments, &threshold);
        let result = eval_raw(&unlock_script, commitment, LockTime::unlocked(), u32::MAX);
        if signers.count_ones() == 2 {
            assert_eq!(result, Ok(()), "signers {signers:#05b}");
        } else {
            assert_eq!(result, Err(Error::ScriptInvalid), "signers {signers:#05b}");
        }
    }
}

/// A PQ input script takes up to 174,080 bytes (170 KiB), the limit that `zcash_script` pins.
#[test]
fn pq_input_script_size_boundary_at_pinned_common_limit() {
    const _: () = assert!(MAX_INPUT_SCRIPT_BYTES == 174_080);

    let _init_guard = zebra_test::init();

    // Maximal arguments with their 3-byte push prefixes, and one shorter argument that sets the
    // length. The body drops them all.
    let full_arguments = MAX_INPUT_SCRIPT_BYTES / (MAX_ARGUMENT_BYTES + 3);
    let arguments = full_arguments + 1;
    let mut body = vec![OP_2DROP; arguments / 2];
    if arguments % 2 == 1 {
        body.push(OP_DROP);
    }
    body.push(OP_1);
    let body_push = minimal_push(&body).len();

    let unlock_script = |len: usize| {
        let last = len - full_arguments * (MAX_ARGUMENT_BYTES + 3) - body_push - 3;
        let mut argument_list = vec![vec![7; MAX_ARGUMENT_BYTES]; full_arguments];
        argument_list.push(vec![7; last]);
        let unlock_script = input_script(&argument_list, &body);
        assert_eq!(unlock_script.len(), len);
        unlock_script
    };

    for len in [MAX_INPUT_SCRIPT_BYTES - 1, MAX_INPUT_SCRIPT_BYTES] {
        let result = eval_raw(
            &unlock_script(len),
            commitment_to(&body),
            LockTime::unlocked(),
            u32::MAX,
        );
        assert_eq!(result, Ok(()), "{len} bytes");
    }

    // A longer input script fails the evaluator's first check. `zcash_primitives` builds and
    // reads a transaction with one, so this check is the only one.
    let too_long = unlock_script(MAX_INPUT_SCRIPT_BYTES + 1);
    assert!(matches!(
        pq::SpendingInput::scan(&too_long),
        Err(pq::Error::InputSize)
    ));
}

/// A 2-of-2 body counts one signature check per key when its signature-sized arguments pay for
/// both. Counting does not verify the signatures. A body that does not match the coin counts
/// nothing.
#[test]
fn a_threshold_pq_spend_counts_one_check_per_key() {
    let _init_guard = zebra_test::init();

    let body = [
        single_key_body(&KEY1.public_key()),
        minimal_push(&KEY2.public_key()),
        vec![OP_CHECKPQSIGADD, OP_2, OP_NUMEQUAL],
    ]
    .concat();
    let signature = vec![0x01; MAX_ARGUMENT_BYTES];
    let input = transparent::PqInput {
        outpoint: transparent::OutPoint {
            hash: transaction::Hash([0x5a; 32]),
            index: 0,
        },
        sequence: 0,
        unlock_script: pq_unlock_script(&[&signature, &signature], &body),
    };

    assert_eq!(
        pq_input_sigop_count(&input, &bonsai_coin(commitment_to(&body))),
        2
    );
    assert_eq!(pq_input_sigop_count(&input, &bonsai_coin([0; 32])), 0);
}

/// A body that copies its one signature would run two checks, but its 7,903-byte input script
/// pays for one. `OP_DUP` takes only an item of at most 520 bytes, so the copy fails before any
/// check runs. The spend counts one check.
#[test]
fn a_signature_cannot_be_copied() {
    let _init_guard = zebra_test::init();

    let pk = KEY1.public_key();
    let body = [
        vec![OP_DUP],
        minimal_push(&pk),
        vec![OP_CHECKPQSIGVERIFY],
        minimal_push(&pk),
        vec![OP_CHECKPQSIG],
    ]
    .concat();
    let commitment = commitment_to(&body);
    let signature = sign_for(&KEY1, commitment, NetworkKind::Regtest, SIGHASH_ALL);
    let unlock_script = input_script(&[signature], &body);
    assert_eq!(unlock_script.len(), 7_903);

    let tx = Arc::new(pq_only_spend(
        &unlock_script,
        LockTime::unlocked(),
        u32::MAX,
    ));
    let coins = with_outpoints(&tx, &[bonsai_coin(commitment)]);
    let cached = CachedFfiTransaction::new(
        tx,
        Arc::new(Vec::new()),
        coins,
        &regtest(),
        NetworkUpgrade::Nu8,
    )
    .expect("the transaction has the NU8 branch ID and its PQ coin");
    assert_eq!(cached.p2sh_sigops(), 1);
    let result = cached.is_valid_pq(0);
    assert!(
        matches!(
            result,
            Err(Error::Pq(pq::Error::Script(script::Error::Interpreter(
                _,
                interpreter::Error::PqDupSize
            ))))
        ),
        "{result:?}"
    );
}

/// A 2-of-21 names more keys than the 20 checks that an input may run. An empty signature runs
/// no check, so only the two signatures are charged: the spend counts two checks, and is valid.
#[test]
fn a_threshold_is_charged_for_its_signatures_not_its_keys() {
    let _init_guard = zebra_test::init();

    let pk = KEY1.public_key();
    let mut body = single_key_body(&pk);
    for _ in 1..21 {
        body.extend(minimal_push(&pk));
        body.push(OP_CHECKPQSIGADD);
    }
    body.extend([OP_2, OP_NUMEQUAL]);
    let commitment = commitment_to(&body);
    let signature = sign_for(&KEY1, commitment, NetworkKind::Regtest, SIGHASH_ALL);
    // Nineteen empty arguments, then the signatures that the first two checks take.
    let mut arguments = vec![Vec::new(); 19];
    arguments.extend([signature.clone(), signature]);

    let tx = Arc::new(pq_only_spend(
        &input_script(&arguments, &body),
        LockTime::unlocked(),
        u32::MAX,
    ));
    let coins = with_outpoints(&tx, &[bonsai_coin(commitment)]);
    let cached = CachedFfiTransaction::new(
        tx,
        Arc::new(Vec::new()),
        coins,
        &regtest(),
        NetworkUpgrade::Nu8,
    )
    .expect("the transaction has the NU8 branch ID and its PQ coin");
    assert_eq!(cached.p2sh_sigops(), 2);
    assert_eq!(cached.is_valid_pq(0), Ok(()));
}

/// A PQ signature commits to the network and to the digest of its input. A signature for
/// Mainnet, or for the transaction with another sequence number, fails on Regtest.
#[test]
fn a_signature_for_another_network_or_digest_fails() {
    let _init_guard = zebra_test::init();

    let body = KEY1.body();
    let commitment = KEY1.lock().commitment;
    let sign = |sequence, network| {
        KEY1.sign(&pq_message(
            commitment,
            LockTime::unlocked(),
            sequence,
            network,
        ))
    };

    assert_eq!(eval(&[sign(u32::MAX, NetworkKind::Regtest)], &body), Ok(()));
    for signature in [
        sign(u32::MAX, NetworkKind::Mainnet),
        sign(1, NetworkKind::Regtest),
    ] {
        let result = eval(&[signature], &body);
        assert!(is_pq_error(&result), "{result:?}");
    }
}

/// `OP_RIPEMD160`, `OP_SHA1` and `OP_HASH160` are invalid anywhere in a PQ body, executed or
/// not, while `OP_SHA256` and `OP_HASH256` still lock a preimage.
#[test]
fn a_pq_body_refuses_the_160_bit_hashes_and_keeps_sha256() {
    let _init_guard = zebra_test::init();

    const OP_EQUAL: u8 = 0x87;
    const OP_RIPEMD160: u8 = 0xa6;
    const OP_SHA1: u8 = 0xa7;
    const OP_SHA256: u8 = 0xa8;
    const OP_HASH160: u8 = 0xa9;
    const OP_HASH256: u8 = 0xaa;

    let is_160_bit_hash_error = |result: &Result<(), Error>| {
        matches!(
            result,
            Err(Error::Pq(pq::Error::Script(script::Error::Interpreter(
                _,
                interpreter::Error::Pq160BitHash
            ))))
        )
    };

    let preimage = vec![7; 32];
    let sha256_lock = [
        vec![OP_SHA256],
        minimal_push(&sha256(&preimage)),
        vec![OP_EQUAL],
    ]
    .concat();
    assert_eq!(eval(std::slice::from_ref(&preimage), &sha256_lock), Ok(()));
    let hash256_lock = [
        vec![OP_HASH256],
        minimal_push(&sha256(&sha256(&preimage))),
        vec![OP_EQUAL],
    ]
    .concat();
    assert_eq!(eval(std::slice::from_ref(&preimage), &hash256_lock), Ok(()));

    // The same shapes are valid with an allowed opcode in place of the refused one.
    assert_eq!(
        eval(std::slice::from_ref(&preimage), &[OP_SHA256, OP_DROP, OP_1]),
        Ok(())
    );
    assert_eq!(eval(&[], &[OP_0, OP_IF, OP_SHA256, OP_ENDIF, OP_1]), Ok(()));

    for opcode in [OP_RIPEMD160, OP_SHA1, OP_HASH160] {
        let executed = eval(std::slice::from_ref(&preimage), &[opcode, OP_DROP, OP_1]);
        assert!(
            is_160_bit_hash_error(&executed),
            "{opcode:#x}: {executed:?}"
        );

        let not_executed = eval(&[], &[OP_0, OP_IF, opcode, OP_ENDIF, OP_1]);
        assert!(
            is_160_bit_hash_error(&not_executed),
            "{opcode:#x}: {not_executed:?}"
        );
    }
}
