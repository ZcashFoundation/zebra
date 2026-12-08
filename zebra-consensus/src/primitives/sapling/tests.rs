//! Tests for the Sapling bundle verifier.
//!
//! Most of these are cache-key completeness tests. [`Cached`] reuses a previous `Ok` for any item
//! whose key matches, so a key that misses one of verification's inputs is a consensus bug: it
//! would accept a bundle that was never checked.
//!
//! Sapling keys its entries the same way Halo2 does — transaction ID, sighash and pool — but its
//! bundles also appear in v4 transactions, which have no witnessed ID. A v4 transaction's legacy
//! ID is the hash of its whole serialization, so it covers the proofs and signatures directly,
//! and its sighash is what carries the block's consensus branch id into the key.

use std::{
    future,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll},
    time::Duration,
};

use rand::{rngs::StdRng, SeedableRng};
use sapling_crypto::{
    builder::{Builder, BundleType, InProgress, Proven, Unsigned},
    keys::SpendAuthorizingKey,
    note_encryption::Zip212Enforcement,
    value::NoteValue,
    zip32::ExtendedSpendingKey,
    Anchor, Bundle, MerklePath, Node, Note, Rseed, NOTE_COMMITMENT_TREE_DEPTH,
};
use tower::{Service, ServiceExt};
use zcash_proofs::prover::LocalTxProver;
use zcash_protocol::value::ZatBalance;
use zebra_chain::{
    block::{Block, Height},
    parameters::{Network, NetworkUpgrade},
    serialization::ZcashDeserializeInto,
    transaction::{self, HashType, SigHash, Transaction, TxVersion, UnminedTxId},
    transparent,
};

use crate::{error::TransactionError, BoxError};

use super::{
    batch_fallback_verifier, prover, verify_single, BatchFallbackService, CacheKey, Cached,
    CachedItem, Item, ShieldedPool, FALLBACK_PERMITS,
};

/// The `verifier` label the test caches report their metrics under.
///
/// Test caches use their own label so their counts never land in the series the production
/// verifier reports.
const TEST_CACHE_VERIFIER_LABEL: &str = "groth16_sapling_test";

/// Returns the mainnet test transactions that carry a Sapling bundle, with the network upgrade
/// each one was mined under.
///
/// Transactions with transparent inputs are skipped, because their sighash needs the previous
/// outputs they spend, which are not in the test vectors.
///
/// The upgrade matters for the tests that actually verify: a V4 sighash commits to the consensus
/// branch id, so a real bundle only verifies under the upgrade its block was mined in. The
/// cache-key tests do not need a valid sighash and pass an upgrade of their own.
fn mined_sapling_transactions() -> Vec<(NetworkUpgrade, Transaction)> {
    let mut transactions = Vec::new();

    for (height, bytes) in zebra_test::vectors::MAINNET_BLOCKS.iter() {
        let block: Block = bytes
            .zcash_deserialize_into()
            .expect("hard-coded test vector must deserialize");

        let nu = NetworkUpgrade::current(&Network::Mainnet, Height(*height));

        for tx in &block.transactions {
            if !tx.inputs().is_empty() {
                continue;
            }

            if item(tx, nu).is_some() {
                transactions.push((nu, tx.as_ref().clone()));
            }
        }
    }

    assert!(
        !transactions.is_empty(),
        "mainnet test blocks must contain a transparent-input-free Sapling transaction"
    );

    transactions
}

/// Returns the mainnet test transactions that carry a Sapling bundle.
fn sapling_transactions() -> Vec<Transaction> {
    mined_sapling_transactions()
        .into_iter()
        .map(|(_, tx)| tx)
        .collect()
}

/// Returns one real mainnet Sapling transaction.
fn sapling_transaction() -> Transaction {
    sapling_transactions()
        .into_iter()
        .next()
        .expect("there is at least one Sapling transaction")
}

/// Returns one real mainnet V4 Sapling transaction, with the network upgrade it was mined under.
fn mined_v4_sapling_transaction() -> (NetworkUpgrade, Transaction) {
    mined_sapling_transactions()
        .into_iter()
        .find(|(_, tx)| tx.tx_version() == TxVersion::V4)
        .expect("mainnet test blocks must contain a V4 Sapling transaction")
}

/// Returns the verification item for `tx`'s Sapling bundle under `nu`, if it has one.
fn item(tx: &Transaction, nu: NetworkUpgrade) -> Option<Item> {
    let all_previous_outputs: Arc<Vec<transparent::Output>> = Arc::new(Vec::new());
    let sighasher = tx
        .sighasher(nu, all_previous_outputs, Arc::new(Vec::new()))
        .ok()?;
    let bundle = sighasher.sapling_bundle()?;

    Some(Item::new(
        bundle,
        sighasher.sighash(HashType::ALL, None),
        tx.unmined_id(),
    ))
}

/// Returns the cache key of `tx`'s Sapling bundle under `nu`.
fn cache_key(tx: &Transaction, nu: NetworkUpgrade) -> CacheKey {
    item(tx, nu)
        .expect("the transaction was selected for having a Sapling bundle")
        .cache_key()
        .expect("every Sapling item carries a cache key")
}

#[test]
fn cache_key_is_deterministic() {
    let tx = sapling_transaction();

    assert_eq!(
        cache_key(&tx, NetworkUpgrade::Nu5),
        cache_key(&tx, NetworkUpgrade::Nu5),
        "the same transaction, sighash, and pool must always produce the same key"
    );
}

#[test]
fn cache_key_distinguishes_different_transactions() {
    let transactions = sapling_transactions();
    let first = transactions.first().expect("there is a first transaction");
    let second = transactions
        .iter()
        .find(|tx| tx.hash() != first.hash())
        .expect("mainnet test blocks must contain two distinct Sapling transactions");

    assert_ne!(
        cache_key(first, NetworkUpgrade::Nu5),
        cache_key(second, NetworkUpgrade::Nu5),
        "two transactions must not share a cache key"
    );
}

/// The sighash separates two verifications of one transaction's bundle.
///
/// One transaction has one transaction ID whatever height it is verified at, but a V4 sighash
/// commits to the consensus branch id of the block that mines it (ZIP 143 and ZIP 243 put it in
/// the BLAKE2b personalization). The sighash is what carries that into the key.
#[test]
fn cache_key_commits_to_the_sighash() {
    let (_nu, tx) = mined_v4_sapling_transaction();

    assert_ne!(
        cache_key(&tx, NetworkUpgrade::Canopy),
        cache_key(&tx, NetworkUpgrade::Nu5),
        "the same bundle verified under two branch ids must not share a cache key"
    );
}

/// The ID of the transaction that per-spend test items claim to be from.
const WTX_ID: transaction::WtxId = transaction::WtxId {
    id: transaction::Hash([0; 32]),
    auth_digest: transaction::AuthDigest([0; 32]),
};

/// A shared-sighash item keeps the key it always had, and an item with per-spend sighashes is
/// keyed on its binding sighash.
#[test]
fn cache_key_holds_the_shared_or_the_binding_sighash() {
    let key = |tx_id, sighash: SigHash| {
        Some(CacheKey::Shielded {
            tx_id,
            sighash: sighash.0,
            pool: ShieldedPool::Sapling,
        })
    };

    for (nu, tx) in mined_sapling_transactions() {
        let shared = item(&tx, nu).expect("the transaction has a bundle");
        let tx_id = tx.unmined_id();

        assert_eq!(
            shared.cache_key(),
            key(tx_id, shared.sighash),
            "the key of a v{} item must not change",
            tx.version(),
        );

        let binding_sighash = SigHash([3; 32]);
        let per_spend = Item::new_with_sighashes(
            shared.bundle,
            &[SigHash([1; 32]), SigHash([2; 32])],
            binding_sighash,
            WTX_ID,
        );

        assert_eq!(
            per_spend.cache_key(),
            key(UnminedTxId::Witnessed(WTX_ID), binding_sighash)
        );
    }
}

/// Returns a Sapling bundle with two spends, two outputs and real proofs, but no signatures yet,
/// and the key that authorizes both spends.
///
/// The spent notes have no value, so the Spend circuit ignores their Merkle paths and the bundle
/// needs no note commitment tree. The two outputs are the dummies the builder pads with.
fn proven_two_spend_bundle() -> (
    Bundle<InProgress<Proven, Unsigned>, ZatBalance>,
    SpendAuthorizingKey,
) {
    let mut rng = StdRng::seed_from_u64(0);
    let extsk = ExtendedSpendingKey::master(&[]).expect("the empty seed gives a valid key");
    let dfvk = extsk.to_diversifiable_full_viewing_key();
    let (_, address) = dfvk.default_address();

    let mut builder = Builder::new(
        Zip212Enforcement::On,
        BundleType::DEFAULT,
        Anchor::empty_tree(),
    );
    for seed in 0..2u8 {
        let note = Note::from_parts(address, NoteValue::ZERO, Rseed::AfterZip212([seed; 32]));
        let path = MerklePath::from_parts(
            vec![Node::from_scalar(jubjub::Base::zero()); NOTE_COMMITMENT_TREE_DEPTH.into()],
            u64::from(seed).into(),
        )
        .expect("the path has one node per tree level");

        builder
            .add_spend(dfvk.fvk().clone(), note, path)
            .expect("a spend of a note with no value matches any anchor");
    }

    let (bundle, _) = builder
        .build::<LocalTxProver, LocalTxProver, _, ZatBalance>(
            std::slice::from_ref(&extsk),
            &mut rng,
        )
        .expect("the spends and their key are consistent")
        .expect("a bundle with spends is not empty");
    assert_eq!(
        (
            bundle.shielded_spends().len(),
            bundle.shielded_outputs().len()
        ),
        (2, 2),
        "the bundle has the two spends, and is padded to two outputs"
    );

    (
        bundle.create_proofs(prover(), prover(), &mut rng, ()),
        extsk.expsk().ask().clone(),
    )
}

/// An item with per-spend sighashes verifies every signature against its own sighash, and only
/// with exactly one sighash per spend.
///
/// The bundle's two spend authorization signatures and its binding signature are made over three
/// different sighashes, the way a v7 transaction is signed. Its two Spend proofs and two Output
/// proofs are real, so the accepted case passes the whole Sapling verification.
#[tokio::test(flavor = "multi_thread")]
async fn each_signature_is_verified_against_its_own_sighash() {
    let _init_guard = zebra_test::init();

    let spends = [SigHash([1; 32]), SigHash([2; 32])];
    let binding = SigHash([3; 32]);
    let other = SigHash([4; 32]);

    let (proven, ask) = proven_two_spend_bundle();
    let bundle = proven
        .apply_signatures_with_sighashes(
            StdRng::seed_from_u64(1),
            &spends.map(|sighash| sighash.0),
            binding.0,
            &[ask],
        )
        .expect("there is one sighash per spend, and the key authorizes both spends");

    let tx_id = UnminedTxId::Legacy(transaction::Hash([0; 32]));
    let shared = |sighash| Item::new(bundle.clone(), sighash, tx_id);
    let per_spend = |spend_sighashes: &[SigHash], binding_sighash| {
        Item::new_with_sighashes(bundle.clone(), spend_sighashes, binding_sighash, WTX_ID)
    };

    let cases = [
        (
            "every signature's own sighash",
            per_spend(&spends, binding),
            true,
        ),
        (
            "the binding sighash shared by every signature",
            shared(binding),
            false,
        ),
        (
            "the first spend's sighash shared by every signature",
            shared(spends[0]),
            false,
        ),
        (
            "the spend sighashes in the wrong order",
            per_spend(&[spends[1], spends[0]], binding),
            false,
        ),
        (
            "a wrong sighash for the second spend",
            per_spend(&[spends[0], other], binding),
            false,
        ),
        ("a wrong binding sighash", per_spend(&spends, other), false),
        ("no spend sighashes", per_spend(&[], binding), false),
        (
            "one spend sighash too few",
            per_spend(&spends[..1], binding),
            false,
        ),
        (
            "one spend sighash too many",
            per_spend(&[spends[0], spends[1], spends[1]], binding),
            false,
        ),
    ];

    let verifier = batch_fallback_verifier();

    for (name, item, is_valid) in cases {
        // The batch verifier and the single-item fallback each hand the item to the library.
        let results = [
            ("single", verify_single(item.clone()).await),
            ("batch", verifier.clone().oneshot(item).await),
        ];

        for (path, result) in results {
            if is_valid {
                result.unwrap_or_else(|error| panic!("{name} must verify ({path}): {error}"));
                continue;
            }

            let error = result
                .expect_err(&format!("{name} must not verify ({path})"))
                .downcast::<TransactionError>()
                .expect("the verifier reports a typed transaction error");
            assert!(
                matches!(*error, TransactionError::SaplingVerificationFailed),
                "{name} ({path}): expected SaplingVerificationFailed, got: {error:?}"
            );
        }
    }
}

/// An inner verification service that counts calls and returns a fixed result.
#[derive(Clone)]
struct CountingVerifier {
    calls: Arc<AtomicUsize>,
    succeeds: bool,
}

impl CountingVerifier {
    fn new(succeeds: bool) -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
            succeeds,
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Service<Item> for CountingVerifier {
    type Response = ();
    type Error = BoxError;
    type Future = future::Ready<Result<(), BoxError>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _item: Item) -> Self::Future {
        self.calls.fetch_add(1, Ordering::SeqCst);

        future::ready(if self.succeeds {
            Ok(())
        } else {
            Err(TransactionError::SaplingVerificationFailed.into())
        })
    }
}

#[tokio::test]
async fn cache_skips_the_inner_service_for_an_already_verified_bundle() {
    let tx = sapling_transaction();
    let inner = CountingVerifier::new(true);
    let mut verifier = Cached::new(inner.clone(), 8, TEST_CACHE_VERIFIER_LABEL);

    for _ in 0..3 {
        verifier
            .ready()
            .await
            .expect("the cache must become ready")
            .call(item(&tx, NetworkUpgrade::Nu5).expect("the transaction has a bundle"))
            .await
            .expect("a valid item must verify");
    }

    assert_eq!(
        inner.calls(),
        1,
        "only the first verification of a bundle may reach the inner service"
    );
}

#[tokio::test]
async fn cache_does_not_reuse_a_result_across_bundles() {
    let transactions = sapling_transactions();
    let inner = CountingVerifier::new(true);
    let mut verifier = Cached::new(inner.clone(), 8, TEST_CACHE_VERIFIER_LABEL);

    for tx in transactions.iter().take(2) {
        verifier
            .ready()
            .await
            .expect("the cache must become ready")
            .call(item(tx, NetworkUpgrade::Nu5).expect("the transaction has a bundle"))
            .await
            .expect("the inner service accepts everything in this test");
    }

    assert_eq!(
        inner.calls(),
        2,
        "bundles with different keys must each be verified"
    );
}

/// A failure is never remembered.
///
/// A batch error is not per-item evidence — `Fallback` resolves those by re-verifying singly —
/// and an error can report that the batch worker shut down rather than that a proof is invalid.
/// Remembering either as "invalid" would make the node reject valid blocks.
#[tokio::test]
async fn cache_does_not_remember_failures() {
    let tx = sapling_transaction();
    let inner = CountingVerifier::new(false);
    let mut verifier = Cached::new(inner.clone(), 8, TEST_CACHE_VERIFIER_LABEL);

    for _ in 0..3 {
        verifier
            .ready()
            .await
            .expect("the cache must become ready")
            .call(item(&tx, NetworkUpgrade::Nu5).expect("the transaction has a bundle"))
            .await
            .expect_err("the inner service rejects everything in this test");
    }

    assert_eq!(
        inner.calls(),
        3,
        "a failed verification must not be remembered"
    );
}

/// The real verification stack, behind a cache private to one test.
///
/// The production [`VERIFIER`](super::VERIFIER) is a process-wide `Lazy`, so its cache carries
/// whatever every other test in this binary has already verified. This builds the same batch and
/// fallback stack behind a fresh cache, so a test can prove what a cold cache does with real
/// Sapling verification underneath.
fn uncached_verification_behind_a_fresh_cache() -> Cached<BatchFallbackService> {
    Cached::new(batch_fallback_verifier(), 8, TEST_CACHE_VERIFIER_LABEL)
}

/// A bundle verified under one network upgrade is not reused under another.
///
/// The sighash is the only key component that separates these two verifications, so this is the
/// end-to-end evidence for keying on it at all: the same bundle, the same transaction ID, a
/// different branch id, and the remembered `Ok` must not answer it.
///
/// Real verification runs underneath, so the second call is not merely a miss — the mainnet
/// signatures do not verify against another era's sighash, and the rejection proves the bundle
/// was actually checked rather than answered from the cache.
#[tokio::test(flavor = "multi_thread")]
async fn a_bundle_verified_under_one_upgrade_is_not_reused_under_another() {
    let _init_guard = zebra_test::init();

    let (mined_upgrade, tx) = mined_v4_sapling_transaction();

    // Any other upgrade that accepts V4 transactions will do: only its branch id matters here.
    let other_upgrade = if mined_upgrade == NetworkUpgrade::Nu5 {
        NetworkUpgrade::Canopy
    } else {
        NetworkUpgrade::Nu5
    };

    let mined_item = item(&tx, mined_upgrade).expect("the transaction has a bundle");
    let other_item = item(&tx, other_upgrade).expect("the transaction has a bundle");
    assert_eq!(
        (
            mined_item.bundle.shielded_spends().len(),
            mined_item.bundle.shielded_outputs().len(),
            *mined_item.bundle.value_balance(),
        ),
        (
            other_item.bundle.shielded_spends().len(),
            other_item.bundle.shielded_outputs().len(),
            *other_item.bundle.value_balance(),
        ),
        "the branch id must not change the parsed bundle, or this test proves nothing"
    );
    assert_ne!(
        mined_item.cache_key(),
        other_item.cache_key(),
        "the two sighashes must produce different keys"
    );

    let verifier = uncached_verification_behind_a_fresh_cache();

    verifier
        .clone()
        .oneshot(mined_item)
        .await
        .expect("a real mainnet Sapling bundle must verify under the upgrade that mined it");

    let error = verifier
        .clone()
        .oneshot(other_item)
        .await
        .expect_err("the same bundle must not verify against another upgrade's sighash");

    let error = error
        .downcast::<TransactionError>()
        .expect("the verifier reports a typed transaction error");
    assert!(
        matches!(*error, TransactionError::SaplingVerificationFailed),
        "expected SaplingVerificationFailed, got: {error:?}"
    );
}

/// A fallback verification doesn't start while all the fallback permits are taken, so the items of
/// failed batches can't all use the Rayon pool at once, and nest until a thread's stack overflows.
#[tokio::test(flavor = "multi_thread")]
async fn fallback_verifications_are_bounded() {
    let _init_guard = zebra_test::init();

    let (mined_upgrade, tx) = mined_v4_sapling_transaction();
    let item = item(&tx, mined_upgrade).expect("the transaction has a bundle");

    let permits = FALLBACK_PERMITS
        .acquire_many(
            rayon::current_num_threads()
                .try_into()
                .expect("thread count fits in u32"),
        )
        .await
        .expect("semaphore is never closed");

    let mut verification = verify_single(item);

    assert!(
        tokio::time::timeout(Duration::from_secs(2), &mut verification)
            .await
            .is_err(),
        "a fallback verification must wait while all the permits are taken"
    );

    drop(permits);

    verification
        .await
        .expect("a valid bundle verifies once a permit is available");
}
