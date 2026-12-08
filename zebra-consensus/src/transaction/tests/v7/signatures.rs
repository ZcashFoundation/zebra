//! Tests that both transaction verifiers check every signature and proof of a V7 transaction
//! ([ZIP 248]).
//!
//! The transaction builder of `zcash_primitives` makes the transactions, with real proofs and
//! signatures, and Zebra parses its bytes. The notes that they spend and the anchors of those
//! notes are made up: the state in these tests accepts every anchor and nullifier.
//!
//! The tests run on the shared runtime because they reach the Sapling and Halo2 verifiers,
//! whose batch workers live on the runtime that first uses them.
//!
//! [ZIP 248]: https://zips.z.cash/zip-0248

use std::{convert::Infallible, future::Future, sync::Arc};

use chrono::{DateTime, Utc};
use orchard::{
    keys::{FullViewingKey, Scope, SpendAuthorizingKey, SpendingKey},
    note::{RandomSeed, Rho},
    tree::MerkleHashOrchard,
    NoteVersion,
};
use rand::{rngs::StdRng, SeedableRng};
use sapling_crypto::{
    value::NoteValue, zip32::ExtendedSpendingKey, MerklePath, Node, Note, Rseed,
    NOTE_COMMITMENT_TREE_DEPTH,
};
use tower::ServiceExt;

use zcash_primitives::transaction::{
    builder::{BuildConfig, Builder, BundlePadding},
    fees::zip317::FeeRule,
    Transaction as BuiltTransaction, TxVersion,
};
use zcash_protocol::{memo::MemoBytes, value::Zatoshis};
use zcash_transparent::{
    address::{Script, TransparentAddress},
    builder::TransparentSigningSet,
    bundle::{OutPoint, TxOut},
};

use zebra_chain::{
    amount::{Amount, NonNegative},
    parameters::Network,
    serialization::ZcashDeserializeInto,
    transaction::{zip317, Transaction},
    transparent,
};

use crate::{
    error::TransactionError,
    transaction::{
        tests::{HALO2_CACHE_VERIFIER, SAPLING_CACHE_VERIFIER},
        BlockRequest, BlockTxVerifier, MempoolRequest, MempoolTxVerifier,
    },
};

use super::{network, state, utxos, NU8_HEIGHT};

/// The value of each transparent output and each note that the test transactions spend, in
/// zatoshis.
pub(crate) const SPENT_VALUE: u64 = 100_000;

/// Returns a builder of a V7 transaction for the block at [`NU8_HEIGHT`], which can have a
/// bundle for each shielded pool that has an anchor.
fn builder(
    sapling_anchor: Option<sapling_crypto::Anchor>,
    orchard_anchor: Option<orchard::Anchor>,
    ironwood_anchor: Option<orchard::Anchor>,
) -> Builder<Network, ()> {
    let mut builder = Builder::new(
        network(),
        NU8_HEIGHT.0.into(),
        BuildConfig::Standard {
            sapling_anchor,
            orchard_anchor,
            ironwood_anchor,
            orchard_padding: BundlePadding::DEFAULT,
            ironwood_padding: BundlePadding::DEFAULT,
        },
    );
    builder
        .propose_version::<Infallible>(TxVersion::V7)
        .expect("V7 is a valid version from NU8");

    builder
}

/// Proves and signs the transaction in `builder`.
///
/// The builder only builds a transaction that follows the ZIP 248 rules of `zcash_primitives`
/// and that pays exactly that library's ZIP 317 fee, which it then states.
fn build(
    builder: Builder<Network, ()>,
    transparent_keys: &TransparentSigningSet,
    sapling_keys: &[ExtendedSpendingKey],
    orchard_keys: &[SpendAuthorizingKey],
) -> BuiltTransaction {
    let prover = crate::primitives::sapling::prover();

    builder
        .build(
            transparent_keys,
            sapling_keys,
            orchard_keys,
            StdRng::seed_from_u64(0),
            prover,
            prover,
            &FeeRule::standard(),
        )
        .expect("the test transaction pays the fee, and has the keys of what it spends")
        .transaction()
        .clone()
}

/// Returns the key that owns the transparent outputs which the test transactions spend, as the
/// set of keys that the builder signs with, and its public key.
fn transparent_key() -> (TransparentSigningSet, secp256k1::PublicKey) {
    let mut keys = TransparentSigningSet::new();
    let public_key = keys.add_key(
        secp256k1::SecretKey::from_secret_bytes([7; 32]).expect("the bytes are a valid key"),
    );

    (keys, public_key)
}

/// Returns the lock script of the transparent outputs which the test transactions spend.
pub(crate) fn lock_script() -> Script {
    TransparentAddress::from_pubkey(&transparent_key().1)
        .script()
        .into()
}

/// Adds an input to `builder` that spends the previous output numbered `id`, which holds
/// [`SPENT_VALUE`] zatoshis.
fn spend_transparent_output(builder: &mut Builder<Network, ()>, id: u8) {
    builder
        .add_transparent_p2pkh_input(
            transparent_key().1,
            OutPoint::new([id; 32], 0),
            TxOut::new(zatoshis(SPENT_VALUE), lock_script()),
        )
        .expect("the output pays to the key");
}

/// Returns the Sapling key that owns the notes which the test transactions spend.
fn sapling_key() -> ExtendedSpendingKey {
    ExtendedSpendingKey::master(&[]).expect("the empty seed gives a valid key")
}

/// Returns the Orchard key that owns the note which the test transactions spend.
fn orchard_key() -> SpendingKey {
    SpendingKey::from_bytes([7; 32]).expect("the bytes are a valid key")
}

/// Returns the address of [`orchard_key`], which is also an Ironwood address.
fn orchard_address() -> orchard::Address {
    FullViewingKey::from(&orchard_key()).address_at(0u32, Scope::External)
}

fn zatoshis(value: u64) -> Zatoshis {
    Zatoshis::from_u64(value).expect("the test values are valid amounts")
}

/// Returns a transaction that spends two transparent outputs to one, and pays `fee`.
fn transparent_transaction(fee: u64) -> BuiltTransaction {
    let mut builder = builder(None, None, None);
    spend_transparent_output(&mut builder, 1);
    spend_transparent_output(&mut builder, 2);
    builder
        .add_transparent_output(
            &TransparentAddress::PublicKeyHash([0; 20]),
            zatoshis(2 * SPENT_VALUE - fee),
        )
        .expect("the output is valid");

    build(builder, &transparent_key().0, &[], &[])
}

/// Returns a transaction that spends two Sapling notes to one, and pays `fee`. The fee leaves
/// the Sapling pool.
fn sapling_transaction(fee: u64) -> BuiltTransaction {
    let key = sapling_key();
    let viewing_key = key.to_diversifiable_full_viewing_key();
    let (_, address) = viewing_key.default_address();

    let notes = [0, 1].map(|seed| {
        Note::from_parts(
            address,
            NoteValue::from_raw(SPENT_VALUE),
            Rseed::AfterZip212([seed; 32]),
        )
    });
    let leaves = [&notes[0], &notes[1]].map(|note| Node::from_cmu(&note.cmu()));
    // The notes are the first two leaves of the tree, so each one's path starts with the other,
    // and they share the rest, which can be any nodes.
    let paths = [0, 1].map(|position: u8| {
        let mut path =
            vec![Node::from_scalar(jubjub::Base::zero()); NOTE_COMMITMENT_TREE_DEPTH.into()];
        path[0] = leaves[usize::from(1 - position)];

        MerklePath::from_parts(path, u64::from(position).into())
            .expect("the path has one node per tree level")
    });
    let anchor = paths[0].root(leaves[0]);

    let mut builder = builder(Some(anchor.into()), None, None);
    for (note, path) in notes.into_iter().zip(paths) {
        builder
            .add_sapling_spend::<Infallible>(viewing_key.fvk().clone(), note, path)
            .expect("both notes are in the tree of the anchor");
    }
    builder
        .add_sapling_output::<Infallible>(
            None,
            address,
            zatoshis(2 * SPENT_VALUE - fee),
            MemoBytes::empty(),
        )
        .expect("the output is valid");

    build(builder, &TransparentSigningSet::new(), &[key], &[])
}

/// Returns a transaction that spends an Orchard note to an Ironwood output, and pays `fee`.
///
/// No value enters the Orchard pool, as the rules from NU6.3 require, and the builder pads each
/// of the two bundles to two actions.
fn orchard_to_ironwood_transaction(fee: u64) -> BuiltTransaction {
    let key = orchard_key();
    let rho = Rho::from_bytes(&[1; 32]).expect("the bytes are a valid nullifier");
    let rseed = (0..=u8::MAX)
        .find_map(|byte| RandomSeed::from_bytes([byte; 32], &rho).into_option())
        .expect("one of the seeds is valid");
    let note = orchard::Note::from_parts(
        orchard_address(),
        orchard::value::NoteValue::from_raw(SPENT_VALUE),
        rho,
        rseed,
        NoteVersion::V2,
    )
    .expect("the note is valid");
    let node = MerkleHashOrchard::from_bytes(&[0; 32]).expect("zero is a valid node");
    let path = orchard::tree::MerklePath::from_parts(0, [node; 32]);
    let anchor = path.root(note.commitment().into());

    let mut builder = builder(None, Some(anchor), Some(orchard::Anchor::empty_tree()));
    builder
        .add_orchard_spend::<Infallible>(FullViewingKey::from(&key), note, path)
        .expect("the note is in the tree of the anchor");
    builder
        .add_ironwood_output::<Infallible>(
            None,
            orchard_address(),
            zatoshis(SPENT_VALUE - fee),
            MemoBytes::empty(),
        )
        .expect("the output is valid");

    build(
        builder,
        &TransparentSigningSet::new(),
        &[],
        &[SpendAuthorizingKey::from(&key)],
    )
}

/// Returns a transaction that spends a transparent output to an Ironwood output, and pays
/// `fee`.
pub(crate) fn ironwood_shielding_transaction(fee: u64) -> BuiltTransaction {
    let mut builder = builder(None, None, Some(orchard::Anchor::empty_tree()));
    spend_transparent_output(&mut builder, 1);
    builder
        .add_ironwood_output::<Infallible>(
            None,
            orchard_address(),
            zatoshis(SPENT_VALUE - fee),
            MemoBytes::empty(),
        )
        .expect("the output is valid");

    build(builder, &transparent_key().0, &[], &[])
}

/// Returns the bytes of `transaction`.
fn bytes(transaction: &BuiltTransaction) -> Vec<u8> {
    let mut bytes = Vec::new();
    transaction
        .write(&mut bytes)
        .expect("writing to a vector does not fail");

    bytes
}

/// A way to break one signature or one proof of a transaction.
struct Tampering {
    name: String,
    /// Bytes that the transaction has exactly once.
    old: Vec<u8>,
    /// The bytes that replace them.
    new: Vec<u8>,
    /// The error of both verifiers for the tampered transaction.
    error: TransactionError,
}

/// Returns `bytes` with its lowest bit at `index` flipped.
fn flipped(bytes: &[u8], index: usize) -> Vec<u8> {
    let mut bytes = bytes.to_vec();
    bytes[index] ^= 1;

    bytes
}

/// Returns a way to break each signature and one proof of each kind of `transaction`.
///
/// A broken signature has one bit flipped in its second half, the `s` value. A broken Sapling
/// proof is a valid proof of another spend or output of the transaction, and a broken Halo2
/// proof has one bit flipped.
fn tamperings(transaction: &BuiltTransaction) -> Vec<Tampering> {
    use zebra_script::Error::{ScriptInvalid, SighashTypeNotAll};
    use TransactionError::{Halo2VerificationFailed, SaplingVerificationFailed};

    let mut tamperings = Vec::new();
    let mut tampering = |name: String, old: &[u8], new: Vec<u8>, error| {
        tamperings.push(Tampering {
            name,
            old: old.to_vec(),
            new,
            error,
        })
    };

    for (index, input) in transaction
        .transparent_bundle()
        .iter()
        .flat_map(|bundle| bundle.vin().iter().enumerate())
    {
        // The unlock script of a P2PKH input pushes a DER signature with a hash type byte
        // after it, then the public key. Its first byte is the length of the first push.
        let unlock_script = &input.script_sig().0 .0;
        let hash_type = usize::from(unlock_script[0]);
        assert_eq!(unlock_script[hash_type], 0x01, "the builder signs for ALL");

        tampering(
            format!("transparent signature {index}"),
            unlock_script,
            flipped(unlock_script, hash_type - 1),
            TransactionError::Script(ScriptInvalid),
        );
        // The signature stays valid for the sighash, which does not cover the hash type.
        let mut sighash_none = unlock_script.clone();
        sighash_none[hash_type] = 0x02;
        tampering(
            format!("transparent hash type {index}"),
            unlock_script,
            sighash_none,
            TransactionError::Script(SighashTypeNotAll),
        );
    }

    if let Some(bundle) = transaction.sapling_bundle() {
        for (index, spend) in bundle.shielded_spends().iter().enumerate() {
            let signature = <[u8; 64]>::from(*spend.spend_auth_sig());
            tampering(
                format!("Sapling spend authorization signature {index}"),
                &signature,
                flipped(&signature, 32),
                SaplingVerificationFailed,
            );
        }

        let signature = <[u8; 64]>::from(bundle.authorization().binding_sig);
        tampering(
            "Sapling binding signature".into(),
            &signature,
            flipped(&signature, 32),
            SaplingVerificationFailed,
        );

        if let [first, second, ..] = bundle.shielded_spends() {
            tampering(
                "Sapling spend proof".into(),
                first.zkproof(),
                second.zkproof().to_vec(),
                SaplingVerificationFailed,
            );
        }
        if let [first, second, ..] = bundle.shielded_outputs() {
            tampering(
                "Sapling output proof".into(),
                first.zkproof(),
                second.zkproof().to_vec(),
                SaplingVerificationFailed,
            );
        }
    }

    for (pool, bundle) in [
        ("Orchard", transaction.orchard_bundle()),
        ("Ironwood", transaction.ironwood_bundle()),
    ] {
        let Some(bundle) = bundle else { continue };

        for (index, action) in bundle.actions().iter().enumerate() {
            let signature = <[u8; 64]>::from(action.authorization());
            tampering(
                format!("{pool} spend authorization signature {index}"),
                &signature,
                flipped(&signature, 32),
                Halo2VerificationFailed,
            );
        }

        let signature = <[u8; 64]>::from(bundle.authorization().binding_signature());
        tampering(
            format!("{pool} binding signature"),
            &signature,
            flipped(&signature, 32),
            Halo2VerificationFailed,
        );

        let proof = bundle.authorization().proof().as_ref();
        tampering(
            format!("{pool} proof"),
            proof,
            flipped(proof, proof.len() / 2),
            Halo2VerificationFailed,
        );
    }

    tamperings
}

/// Returns the transaction that `bytes` holds once its one copy of `old` is replaced by `new`.
fn tampered(bytes: &[u8], old: &[u8], new: &[u8]) -> Arc<Transaction> {
    assert_eq!(old.len(), new.len(), "the transaction keeps its layout");
    let positions: Vec<usize> = bytes
        .windows(old.len())
        .enumerate()
        .filter_map(|(position, window)| (window == old).then_some(position))
        .collect();
    let [position] = positions[..] else {
        panic!("the transaction has the replaced bytes once, found them at {positions:?}")
    };

    let mut bytes = bytes.to_vec();
    bytes[position..position + new.len()].copy_from_slice(new);

    bytes
        .zcash_deserialize_into()
        .expect("signatures and proofs are not checked when a transaction is parsed")
}

/// The Sapling and Halo2 verifiers that a test verification uses.
#[derive(Clone, Copy)]
enum ShieldedVerifiers {
    /// The ones that the transaction verifiers pick, as a node uses them. They keep what they
    /// verify in caches that all verifications share.
    Picked,
    /// The test's own, which have verified nothing yet. They hide which Halo2 verifier, and so
    /// which circuit key, the transaction verifiers pick.
    EmptyCaches,
}

/// Runs `verification` with the Sapling and Halo2 verifiers that `verifiers` names.
async fn with_shielded_verifiers<F: Future>(
    verifiers: ShieldedVerifiers,
    verification: F,
) -> F::Output {
    if let ShieldedVerifiers::Picked = verifiers {
        return verification.await;
    }

    let halo2 = crate::primitives::halo2::cached_orchard_v6_verifier().isolated();
    let sapling = crate::primitives::sapling::VERIFIER.isolated();

    HALO2_CACHE_VERIFIER
        .scope(halo2, SAPLING_CACHE_VERIFIER.scope(sapling, verification))
        .await
}

/// Returns the fee that the block and the mempool transaction verifier report for
/// `transaction` at [`NU8_HEIGHT`], in that order, or their errors.
///
/// The chain has the transparent outputs that the test transactions spend. With
/// [`ShieldedVerifiers::EmptyCaches`], each verifier starts with empty Sapling and Halo2 caches,
/// so the second one does not take the first one's verification of the proofs and shielded
/// signatures. The script verifier's cache can't be emptied, so the second verifier takes the
/// first one's verification of the transparent inputs of a valid transaction. A failed
/// verification is never taken from a cache.
async fn fees(
    transaction: &Arc<Transaction>,
    verifiers: ShieldedVerifiers,
) -> [Result<Amount<NonNegative>, TransactionError>; 2] {
    let network = network();
    let lock_script = transparent::Script::new(&lock_script().0 .0);
    let utxos = Arc::new(utxos(transaction, SPENT_VALUE, &lock_script));

    let block = with_shielded_verifiers(
        verifiers,
        BlockTxVerifier::new(&network, state(utxos.clone())).oneshot(BlockRequest {
            transaction_hash: transaction.hash(),
            transaction: transaction.clone(),
            known_utxos: utxos.clone(),
            height: NU8_HEIGHT,
            time: DateTime::<Utc>::MAX_UTC,
        }),
    )
    .await
    .map(|response| {
        response
            .miner_fee
            .expect("only a coinbase transaction has no fee")
    });
    let mempool = with_shielded_verifiers(
        verifiers,
        MempoolTxVerifier::new_for_tests(&network, state(utxos)).oneshot(MempoolRequest {
            transaction: transaction.clone().into(),
            height: NU8_HEIGHT,
        }),
    )
    .await
    .map(|response| response.transaction.miner_fee);

    [block, mempool]
}

/// Checks that both verifiers accept the transaction that `build` returns for `stated_fee`,
/// and report that fee for it, with the Sapling and Halo2 verifiers that they pick and with
/// ones that have empty caches, and that they reject it with exactly one signature or proof
/// broken, in each of the ways named in `expected_tamperings`.
///
/// Also checks that the transaction states `stated_fee`, which is the ZIP 317 fee of
/// `zcash_primitives` because its builder accepts no other, and that Zebra's own ZIP 317
/// numbers for it are `conventional_actions` and `conventional_fee`.
fn check_signatures_and_proofs(
    build: fn(u64) -> BuiltTransaction,
    stated_fee: u64,
    conventional_actions: u32,
    conventional_fee: u64,
    expected_tamperings: &[&str],
) {
    let _init_guard = zebra_test::init();

    let built = build(stated_fee);
    let bytes = bytes(&built);
    let transaction: Arc<Transaction> = bytes
        .zcash_deserialize_into()
        .expect("Zebra reads a transaction that zcash_primitives wrote");
    assert_eq!(transaction.version(), 7);
    assert_eq!(
        built.value_pool_deltas().fee().map(u64::from),
        Some(stated_fee)
    );
    assert_eq!(
        (
            zip317::conventional_actions(&transaction),
            u64::from(zip317::conventional_fee(&transaction)),
        ),
        (conventional_actions, conventional_fee)
    );

    let tamperings = tamperings(&built);
    assert_eq!(
        tamperings
            .iter()
            .map(|tampering| tampering.name.as_str())
            .collect::<Vec<_>>(),
        expected_tamperings
    );

    zebra_test::MULTI_THREADED_RUNTIME.block_on(async {
        let fee = Amount::try_from(stated_fee).expect("the fee is a valid amount");
        assert_eq!(
            fees(&transaction, ShieldedVerifiers::EmptyCaches).await,
            [Ok(fee), Ok(fee)]
        );
        // The shared caches don't have this transaction yet, so the block verifier's verdict
        // comes from the Sapling and Halo2 verifiers that it picks, and so from their keys.
        assert_eq!(
            fees(&transaction, ShieldedVerifiers::Picked).await,
            [Ok(fee), Ok(fee)],
            "with the verifiers that the transaction verifiers pick"
        );

        for Tampering {
            name,
            old,
            new,
            error,
        } in tamperings
        {
            let tampered = tampered(&bytes, &old, &new);
            // Only authorizing data has changed, so every rule that is checked before the
            // signatures and proofs still passes.
            assert_eq!(tampered.hash(), transaction.hash(), "{name}");
            assert_ne!(tampered.unmined_id(), transaction.unmined_id(), "{name}");

            assert_eq!(
                fees(&tampered, ShieldedVerifiers::EmptyCaches).await,
                [Err(error.clone()), Err(error)],
                "{name}"
            );
        }
    });
}

/// The signature of each transparent input of a V7 transaction is verified, and must have the
/// `SIGHASH_ALL` hash type.
#[test]
fn v7_transparent_signatures_are_verified() {
    check_signatures_and_proofs(
        transparent_transaction,
        2_000,
        2,
        800,
        &[
            "transparent signature 0",
            "transparent hash type 0",
            "transparent signature 1",
            "transparent hash type 1",
        ],
    );
}

/// The spend authorization signature of each Sapling spend of a V7 transaction is verified, and
/// so are its Sapling binding signature, its Spend proofs and its Output proofs.
#[test]
fn v7_sapling_signatures_and_proofs_are_verified() {
    check_signatures_and_proofs(
        sapling_transaction,
        2_000,
        2,
        800,
        &[
            "Sapling spend authorization signature 0",
            "Sapling spend authorization signature 1",
            "Sapling binding signature",
            "Sapling spend proof",
            "Sapling output proof",
        ],
    );
}

/// The spend authorization signature of each Orchard and each Ironwood action of a V7
/// transaction is verified, and so are the binding signature and the proof of both bundles.
#[test]
fn v7_orchard_and_ironwood_signatures_and_proofs_are_verified() {
    check_signatures_and_proofs(
        orchard_to_ironwood_transaction,
        4_000,
        4,
        1_600,
        &[
            "Orchard spend authorization signature 0",
            "Orchard spend authorization signature 1",
            "Orchard binding signature",
            "Orchard proof",
            "Ironwood spend authorization signature 0",
            "Ironwood spend authorization signature 1",
            "Ironwood binding signature",
            "Ironwood proof",
        ],
    );
}

/// The signatures and the proof of a V7 transaction that has a transparent input and an
/// Ironwood bundle are verified: all its sighashes cover the transparent output that it spends.
#[test]
fn v7_ironwood_shielding_signatures_and_proof_are_verified() {
    check_signatures_and_proofs(
        ironwood_shielding_transaction,
        3_000,
        3,
        1_200,
        &[
            "transparent signature 0",
            "transparent hash type 0",
            "Ironwood spend authorization signature 0",
            "Ironwood spend authorization signature 1",
            "Ironwood binding signature",
            "Ironwood proof",
        ],
    );
}

/// Returns the number of times that the Sapling, Orchard and Ironwood bundles of `transaction`,
/// in that order, reached the verifiers behind the caches of `sapling` and `halo2`. The
/// transaction verifiers make the same cache keys for them.
fn inner_calls(
    transaction: &Arc<Transaction>,
    sapling: &crate::primitives::sapling::VerifierService,
    halo2: &crate::primitives::halo2::CachedVerifierService,
) -> [usize; 3] {
    use crate::primitives;

    let lock_script = transparent::Script::new(&lock_script().0 .0);
    let spent_output = transparent::Output::new(SPENT_VALUE.try_into().unwrap(), lock_script);
    let spent_outputs = vec![spent_output; transaction.inputs().len()];
    let cached = zebra_script::CachedFfiTransaction::new_legacy(
        transaction.clone(),
        Arc::new(spent_outputs),
        zebra_chain::parameters::NetworkUpgrade::Nu8,
    )
    .expect("the transaction has the NU8 branch ID");
    let sighasher = cached.sighasher();
    let zebra_chain::transaction::UnminedTxId::Witnessed(wtx_id) = transaction.unmined_id() else {
        panic!("a V7 transaction has a witnessed ID")
    };

    let halo2_calls = |bundle: Option<_>, sighashes: Option<(Vec<_>, _)>| {
        bundle.map_or(0, |bundle| {
            let (actions, binding) = sighashes.expect("a V7 bundle has sighashes");
            let item = primitives::halo2::Item::new_with_sighashes(
                bundle,
                &actions,
                binding,
                Some(wtx_id),
            );
            primitives::halo2::inner_calls_for(halo2, &item)
        })
    };

    [
        sighasher.sapling_bundle().map_or(0, |bundle| {
            let (spends, binding) = sighasher
                .v7_sapling_sighashes()
                .expect("a V7 bundle has sighashes");
            let item =
                primitives::sapling::Item::new_with_sighashes(bundle, &spends, binding, wtx_id);
            primitives::sapling::inner_calls_for(sapling, &item)
        }),
        halo2_calls(sighasher.orchard_bundle(), sighasher.v7_orchard_sighashes()),
        halo2_calls(
            sighasher.ironwood_bundle(),
            sighasher.v7_ironwood_sighashes(),
        ),
    ]
}

/// Checks the Sapling and Halo2 caches with the V7 transaction that `build` returns for `fee`,
/// which has the shielded bundles that `pools` marks, in the order Sapling, Orchard, Ironwood.
///
/// All verifications share one Sapling and one Halo2 cache, in front of the verifiers that a
/// node uses:
///
/// 1. the transaction with one anchor, signature or proof changed is rejected, and each
///    verification of it reaches the verifier, so its failure is not in the cache;
/// 2. the valid transaction is accepted by both transaction verifiers, and each of its bundles
///    reaches the verifier once;
/// 3. the changed transactions, which have the same mined ID, are still rejected, and still
///    reach the verifier.
fn check_shielded_caches(build: fn(u64) -> BuiltTransaction, fee: u64, pools: [bool; 3]) {
    const POOLS: [&str; 3] = ["Sapling", "Orchard", "Ironwood"];

    let _init_guard = zebra_test::init();

    let built = build(fee);
    let bytes = bytes(&built);
    let transaction: Arc<Transaction> = bytes.zcash_deserialize_into().unwrap();

    // The changed transactions, with the index of the pool whose bundle is changed.
    let mut changed: Vec<(String, usize, Arc<Transaction>)> = tamperings(&built)
        .into_iter()
        .filter_map(|tampering| {
            let pool = POOLS
                .iter()
                .position(|pool| tampering.name.starts_with(pool))?;
            let transaction = tampered(&bytes, &tampering.old, &tampering.new);
            Some((tampering.name, pool, transaction))
        })
        .collect();
    // Another valid anchor: the canonical encoding of the number two.
    let mut other_anchor = [0; 32];
    other_anchor[0] = 2;
    let anchors = [
        built
            .sapling_bundle()
            .map(|bundle| bundle.shielded_spends()[0].anchor().to_bytes()),
        built.orchard_bundle().map(|b| b.anchor().to_bytes()),
        built.ironwood_bundle().map(|b| b.anchor().to_bytes()),
    ];
    assert_eq!(anchors.map(|anchor| anchor.is_some()), pools);
    for (pool, anchor) in anchors.into_iter().enumerate() {
        let Some(anchor) = anchor else { continue };
        let transaction = tampered(&bytes, &anchor, &other_anchor);
        changed.push((format!("{} anchor", POOLS[pool]), pool, transaction));
    }

    let network = network();
    let lock_script = transparent::Script::new(&lock_script().0 .0);
    let utxos = Arc::new(utxos(&transaction, SPENT_VALUE, &lock_script));
    let in_block = |transaction: &Arc<Transaction>| {
        BlockTxVerifier::new(&network, state(utxos.clone())).oneshot(BlockRequest {
            transaction_hash: transaction.hash(),
            transaction: transaction.clone(),
            known_utxos: utxos.clone(),
            height: NU8_HEIGHT,
            time: DateTime::<Utc>::MAX_UTC,
        })
    };
    let in_mempool = |transaction: &Arc<Transaction>| {
        MempoolTxVerifier::new_for_tests(&network, state(utxos.clone())).oneshot(MempoolRequest {
            transaction: transaction.clone().into(),
            height: NU8_HEIGHT,
        })
    };

    zebra_test::MULTI_THREADED_RUNTIME.block_on(async {
        let halo2 = crate::primitives::halo2::cached_orchard_v6_verifier().isolated();
        let sapling = crate::primitives::sapling::VERIFIER.isolated();
        let calls = |transaction| inner_calls(transaction, &sapling, &halo2);

        let verifications = async {
            for after_the_valid_one in [false, true] {
                for (name, pool, changed) in &changed {
                    assert_eq!(changed.hash(), transaction.hash(), "{name}");
                    assert_ne!(changed.unmined_id(), transaction.unmined_id(), "{name}");
                    let error = if *pool == 0 {
                        TransactionError::SaplingVerificationFailed
                    } else {
                        TransactionError::Halo2VerificationFailed
                    };

                    let calls_before = if after_the_valid_one { 2 } else { 0 };
                    assert_eq!(calls(changed)[*pool], calls_before, "{name}");
                    assert_eq!(
                        in_mempool(changed).await.err(),
                        Some(error.clone()),
                        "{name}"
                    );
                    assert_eq!(calls(changed)[*pool], calls_before + 1, "{name}");
                    assert_eq!(in_block(changed).await.err(), Some(error), "{name}");
                    assert_eq!(calls(changed)[*pool], calls_before + 2, "{name}");
                }

                if !after_the_valid_one {
                    assert_eq!(calls(&transaction), [0; 3]);
                    in_mempool(&transaction).await.expect("it is valid");
                    assert_eq!(calls(&transaction), pools.map(usize::from));
                }
                in_block(&transaction).await.expect("it is valid");
                assert_eq!(
                    calls(&transaction),
                    pools.map(usize::from),
                    "the block verifier takes the mempool's verification from the caches"
                );
            }
        };
        HALO2_CACHE_VERIFIER
            .scope(
                halo2.clone(),
                SAPLING_CACHE_VERIFIER.scope(sapling.clone(), verifications),
            )
            .await;
    });
}

/// The Sapling cache only answers for the V7 transaction whose bundle was verified, not for one
/// with the same mined ID and another anchor, signature or proof.
#[test]
fn v7_sapling_cache_is_reused_only_for_the_same_authorizing_data() {
    check_shielded_caches(sapling_transaction, 2_000, [true, false, false]);
}

/// The Halo2 cache only answers for the V7 transaction whose Orchard and Ironwood bundles were
/// verified, not for one with the same mined ID and another anchor, signature or proof.
#[test]
fn v7_halo2_cache_is_reused_only_for_the_same_authorizing_data() {
    check_shielded_caches(orchard_to_ironwood_transaction, 4_000, [false, true, true]);
}

/// A V7 transaction with valid proofs and signatures that spends one note twice is rejected.
#[test]
fn v7_transaction_that_spends_a_note_twice_is_rejected() {
    let _init_guard = zebra_test::init();

    let key = sapling_key();
    let viewing_key = key.to_diversifiable_full_viewing_key();
    let (_, address) = viewing_key.default_address();
    let note = Note::from_parts(
        address,
        NoteValue::from_raw(SPENT_VALUE),
        Rseed::AfterZip212([0; 32]),
    );
    let path = MerklePath::from_parts(
        vec![Node::from_scalar(jubjub::Base::zero()); NOTE_COMMITMENT_TREE_DEPTH.into()],
        0.into(),
    )
    .unwrap();
    let anchor = path.root(Node::from_cmu(&note.cmu()));
    let mut sapling = builder(Some(anchor.into()), None, None);
    for _ in 0..2 {
        sapling
            .add_sapling_spend::<Infallible>(viewing_key.fvk().clone(), note.clone(), path.clone())
            .unwrap();
    }
    sapling
        .add_sapling_output::<Infallible>(
            None,
            address,
            zatoshis(2 * SPENT_VALUE - 2_000),
            MemoBytes::empty(),
        )
        .unwrap();
    let sapling = build(sapling, &TransparentSigningSet::new(), &[key], &[]);

    let key = orchard_key();
    let mut twice = Vec::new();
    for ironwood in [false, true] {
        let rho = Rho::from_bytes(&[1; 32]).unwrap();
        let rseed = (0..=u8::MAX)
            .find_map(|byte| RandomSeed::from_bytes([byte; 32], &rho).into_option())
            .unwrap();
        let note = orchard::Note::from_parts(
            orchard_address(),
            orchard::value::NoteValue::from_raw(SPENT_VALUE),
            rho,
            rseed,
            if ironwood {
                NoteVersion::V3
            } else {
                NoteVersion::V2
            },
        )
        .unwrap();
        let node = MerkleHashOrchard::from_bytes(&[0; 32]).unwrap();
        let path = orchard::tree::MerklePath::from_parts(0, [node; 32]);
        let anchor = path.root(note.commitment().into());
        let mut builder = builder(
            None,
            (!ironwood).then_some(anchor),
            Some(if ironwood {
                anchor
            } else {
                orchard::Anchor::empty_tree()
            }),
        );
        for _ in 0..2 {
            let viewing_key = FullViewingKey::from(&key);
            if ironwood {
                builder.add_ironwood_spend::<Infallible>(viewing_key, note, path.clone())
            } else {
                builder.add_orchard_spend::<Infallible>(viewing_key, note, path.clone())
            }
            .unwrap();
        }
        let fee = if ironwood { 2_000 } else { 4_000 };
        builder
            .add_ironwood_output::<Infallible>(
                None,
                orchard_address(),
                zatoshis(2 * SPENT_VALUE - fee),
                MemoBytes::empty(),
            )
            .unwrap();
        let keys = [SpendAuthorizingKey::from(&key)];
        twice.push(build(builder, &TransparentSigningSet::new(), &[], &keys));
    }

    zebra_test::MULTI_THREADED_RUNTIME.block_on(async {
        for (pool, built) in [
            ("Sapling", &sapling),
            ("Orchard", &twice[0]),
            ("Ironwood", &twice[1]),
        ] {
            let transaction: Arc<Transaction> = bytes(built).zcash_deserialize_into().unwrap();
            for verdict in fees(&transaction, ShieldedVerifiers::EmptyCaches).await {
                let is_double_spend = match pool {
                    "Sapling" => {
                        matches!(verdict, Err(TransactionError::DuplicateSaplingNullifier(_)))
                    }
                    "Orchard" => {
                        matches!(verdict, Err(TransactionError::DuplicateOrchardNullifier(_)))
                    }
                    _ => matches!(
                        verdict,
                        Err(TransactionError::DuplicateIronwoodNullifier(_))
                    ),
                };
                assert!(is_double_spend, "{pool}: {verdict:?}");
            }
        }
    });
}

/// Both verifiers apply the lock time of a V7 transaction, which is in its transparent bundle.
#[tokio::test]
async fn v7_lock_time_is_checked() {
    use zcash_primitives::transaction::{
        zip248::{BundleId, BundleType, BundleVariant, ValuePoolDeltas},
        Authorized, TransactionData,
    };
    use zcash_transparent::bundle::{self, TxIn};

    let _init_guard = zebra_test::init();

    // The transaction is final in a block above its lock time, or if its input is final.
    for (lock_time, sequence, is_locked) in [
        (NU8_HEIGHT.0 - 1, 0, false),
        (NU8_HEIGHT.0, 0, true),
        (NU8_HEIGHT.0, u32::MAX, false),
    ] {
        let deltas = [(BundleType::TRANSPARENT, 1_000), (BundleType::FEE, -1_000)].map(
            |(bundle_type, value)| {
                (
                    BundleId::new(bundle_type, BundleVariant::DEFAULT),
                    zcash_protocol::value::ZatBalance::from_i64(value).unwrap(),
                )
            },
        );
        let transparent = bundle::Bundle::from_parts(
            vec![TxIn::from_parts(
                OutPoint::new([1; 32], 0),
                Script::default(),
                sequence,
            )],
            vec![TxOut::new(zatoshis(SPENT_VALUE - 1_000), lock_script())],
            Vec::new(),
            Vec::new(),
            bundle::Authorized,
        );
        let data = TransactionData::<Authorized>::from_parts_with_value_pool_deltas(
            TxVersion::V7,
            zcash_protocol::consensus::BranchId::Nu8,
            lock_time,
            0.into(),
            ValuePoolDeltas::from_entries(deltas).unwrap(),
            Some(transparent),
            None,
            None,
            None,
            None,
            None,
            Default::default(),
        )
        .unwrap();
        let transaction: Arc<Transaction> = bytes(&data.freeze().unwrap())
            .zcash_deserialize_into()
            .unwrap();
        assert_eq!(transaction.raw_lock_time(), lock_time);

        // The input has no signature, so a transaction that is not locked fails later.
        for verdict in fees(&transaction, ShieldedVerifiers::Picked).await {
            let error = verdict.expect_err("the input has no signature");
            assert_eq!(
                matches!(error, TransactionError::LockedUntilAfterBlockHeight(_)),
                is_locked,
                "{lock_time} {sequence}: {error:?}"
            );
            assert!(
                is_locked
                    || matches!(
                        error,
                        TransactionError::Script(_) | TransactionError::NonStandardInputs
                    ),
                "{error:?}"
            );
        }
    }
}
