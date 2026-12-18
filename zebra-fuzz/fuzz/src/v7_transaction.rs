//! Oracle for ZIP 248 (V7) transactions: Zebra's V7 wire framer, parse-time
//! checks, round-trip canonicality, and the glue that wraps `zcash_primitives`.
//!
//! Zebra's [`Transaction`] wraps a `zcash_primitives` transaction, and its
//! `hash`, `auth_digest` and V7 signature hashes are computed by that same
//! library. Comparing those digests against `zcash_primitives` would compare the
//! library with itself, so this oracle doesn't. It checks the code that is
//! Zebra's own:
//!
//! - `read_v7_bytes`, the framer that reads a V7 transaction's bytes before
//!   `zcash_primitives` parses them, must consume exactly the bytes that
//!   `zcash_primitives::transaction::Transaction::read` consumes.
//! - Zebra's parse-time checks must not reject a V7 transaction that passes
//!   `zcash_primitives`' V7 consensus rules, except for the stricter checks that
//!   Zebra documents in `deserialize_and_check`.
//! - Every accepted transaction re-serializes, and decode -> encode is
//!   byte-for-byte idempotent, with stable identifiers.
//! - The accessors, synchronous consensus checks and ZIP 317 fee calculation
//!   don't panic, and their counts agree with each other.
//! - `SigHasher`'s mapping from input and action positions to V7 signature
//!   contexts gives the same hashes as asking `V7SighashData` directly, and it
//!   rejects mismatched spent coins without panicking.
//!
//! It can't detect a disagreement between this `zcash_primitives` version and
//! another implementation of ZIP 248, such as the authorizing data digest
//! mismatch that split Zebra 8.0.0-rc.0 from Testnet. That needs an independent
//! implementation or independent test vectors.

use std::io::Cursor;
use std::ops::Deref;
use std::sync::Arc;

use zcash_primitives::transaction::{
    self as zp_tx,
    sighash::{V7SighashData, V7SignatureContext},
};
use zcash_protocol::consensus::BranchId;
use zcash_protocol::value::Zatoshis;
use zcash_transparent::bundle::pq as zp_pq;
use zcash_transparent::sighash::TransparentSigningContext;

use zebra_chain::amount::Amount;
use zebra_chain::block::MAX_BLOCK_BYTES;
use zebra_chain::parameters::NetworkUpgrade;
use zebra_chain::serialization::{ZcashDeserialize, ZcashSerialize};
use zebra_chain::transaction::{
    zip317, Hash, HashType, SigHash, SigHasher, Transaction, TxVersion, UnminedTxId, WtxId,
};
use zebra_chain::transparent::{self, PqFormat, PqLock, PqOutput, PqScheme};
use zebra_consensus::transaction::check;

/// Header bytes of an Overwintered V7 transaction (version 7 with `fOverwintered` set).
const V7_HEADER: [u8; 4] = 0x8000_0007_u32.to_le_bytes();

/// Synthetic spent coins paired with a parsed transaction for sighash wrapper checks.
struct SyntheticSpent {
    legacy: Arc<Vec<transparent::Output>>,
    pq: Arc<Vec<(transparent::OutPoint, PqOutput)>>,
}

/// What the oracle did with an input, for tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Zebra rejected the input.
    Rejected,
    /// Zebra accepted a transaction that isn't V7.
    NonV7Accepted,
    /// Zebra accepted a V7 transaction, and every check passed.
    V7Checked,
}

/// Runs every check on `data`. Panics if a check fails.
pub fn check_v7_transaction(data: &[u8]) -> Outcome {
    let mut zebra_cursor = Cursor::new(data);
    let zebra_res = Transaction::zcash_deserialize(&mut zebra_cursor);
    let zebra_consumed = zebra_cursor.position();

    let mut zp_cursor = Cursor::new(data);
    let zp_res = zp_tx::Transaction::read(&mut zp_cursor, BranchId::Nu8);
    let zp_consumed = zp_cursor.position();

    let tx = match zebra_res {
        Ok(tx) => tx,
        Err(zebra_err) => {
            if data.starts_with(&V7_HEADER) {
                if let Ok(zp_tx) = zp_res {
                    check_rejection_is_documented(&zp_tx, zp_consumed, &zebra_err);
                }
            }
            return Outcome::Rejected;
        }
    };

    let rt_tx = check_round_trip(&tx);
    if tx.tx_version() != TxVersion::V7 {
        return Outcome::NonV7Accepted;
    }

    let zp_tx = zp_res.expect(
        "zcash_primitives must parse the bytes of a V7 transaction that Zebra's framer accepted",
    );
    assert_eq!(zp_tx.version(), TxVersion::V7);
    assert_eq!(
        zebra_consumed, zp_consumed,
        "read_v7_bytes and zcash_primitives must consume the same number of bytes",
    );

    check_v7_identifiers(&tx, &rt_tx);
    check_accessors_and_rules(&tx);
    check_sighash_wrapper(&tx, &zp_tx);

    Outcome::V7Checked
}

/// Checks that decode -> encode is byte-for-byte idempotent and preserves `txid`.
fn check_round_trip(tx: &Transaction) -> Transaction {
    let re_encoded = tx
        .zcash_serialize_to_vec()
        .expect("serializing a parsed transaction to a Vec can't fail");
    let mut rt_cursor = Cursor::new(re_encoded.as_slice());
    let rt_tx = Transaction::zcash_deserialize(&mut rt_cursor)
        .expect("a re-serialized transaction must parse");
    assert_eq!(
        rt_cursor.position() as usize,
        re_encoded.len(),
        "parsing a re-serialized transaction must consume all of it",
    );
    assert_eq!(
        rt_tx
            .zcash_serialize_to_vec()
            .expect("serializing to a Vec can't fail"),
        re_encoded,
        "decode -> encode must be idempotent",
    );
    assert_eq!(
        rt_tx.hash(),
        tx.hash(),
        "the txid must survive a round trip"
    );
    rt_tx
}

/// Checks that V7 authorizing digest and `unmined_id` survive a round trip.
fn check_v7_identifiers(tx: &Transaction, rt_tx: &Transaction) {
    let auth_digest = tx
        .auth_digest()
        .expect("a V7 transaction has an authorizing data digest");
    assert_eq!(
        rt_tx.auth_digest(),
        Some(auth_digest),
        "the authorizing data digest must survive a round trip",
    );
    assert_eq!(
        tx.unmined_id(),
        UnminedTxId::Witnessed(WtxId {
            id: tx.hash(),
            auth_digest,
        }),
        "a V7 transaction's unmined ID is its txid and authorizing data digest",
    );
}

/// Returns `true` if `zp_tx` contains a null-outpoint transparent input whose BIP-34 height or
/// script length fails Zebra's parse-time `transparent::Input` check.
fn has_invalid_coinbase_input(zp_tx: &zp_tx::Transaction) -> bool {
    let Some(bundle) = zp_tx.transparent_bundle() else {
        return false;
    };
    bundle.vin().iter().any(|txin| {
        if *txin.prevout() != zcash_transparent::bundle::OutPoint::NULL {
            return false;
        }
        let null_op = transparent::OutPoint {
            hash: Hash([0; 32]),
            index: u32::MAX,
        };
        let script = transparent::Script::new(&txin.script_sig().0 .0);
        let mut raw = Vec::new();
        if null_op.zcash_serialize(&mut raw).is_err() || script.zcash_serialize(&mut raw).is_err() {
            return true;
        }
        raw.extend_from_slice(&txin.sequence().to_le_bytes());
        transparent::Input::zcash_deserialize(raw.as_slice()).is_err()
    })
}

/// Returns `true` if `zp_tx` is a coinbase transaction with Sapling spends.
fn has_coinbase_sapling_spends(zp_tx: &zp_tx::Transaction) -> bool {
    zp_tx::coinbase::is_coinbase(zp_tx.deref())
        && zp_tx
            .sapling_bundle()
            .is_some_and(|bundle| !bundle.shielded_spends().is_empty())
}

/// Panics unless Zebra's rejection of a V7 transaction that `zcash_primitives` parsed is
/// explained by `zcash_primitives`' own V7 consensus rules, or by one of the stricter
/// parse-time checks that Zebra documents in `deserialize_and_check`.
fn check_rejection_is_documented(
    zp_tx: &zp_tx::Transaction,
    zp_consumed: u64,
    zebra_err: &impl std::fmt::Debug,
) {
    if zp_tx.version() != TxVersion::V7 || zp_consumed > MAX_BLOCK_BYTES {
        return;
    }

    // A transaction that breaks the V7 consensus rules can be rejected at any point. This
    // covers unregistered bundle types and variants, which Zebra's framer can also reject
    // because it reads their IDs with a protocol message size limit.
    if zp_tx.check_v7_consensus_rules().is_err() {
        return;
    }

    let documented = zp_tx.consensus_branch_id() != BranchId::Nu8
        || !zp_tx.uninterpreted_bundles().is_empty()
        || has_invalid_coinbase_input(zp_tx)
        || has_coinbase_sapling_spends(zp_tx);

    assert!(
        documented,
        "Zebra rejected a V7 transaction that passes zcash_primitives' V7 consensus rules, \
         without a documented reason: {zebra_err:?}",
    );
}

/// Drives the accessors, the synchronous consensus checks and the ZIP 317 fee calculation,
/// and checks that their counts agree.
fn check_accessors_and_rules(tx: &Transaction) {
    assert_eq!(tx.version(), 7);
    assert!(tx.is_overwintered());

    let nu = tx
        .network_upgrade()
        .expect("Zebra only parses a V7 transaction with a known branch ID");
    assert!(
        nu >= NetworkUpgrade::Nu8,
        "a V7 transaction is NU8 or later"
    );

    check_transparent_accessors(tx);
    drive_shielded_and_consensus_checks(tx, nu);

    let fee = zip317::conventional_fee(tx);
    assert!(
        fee.zatoshis() >= (2 * zip317::MARGINAL_FEE) as i64,
        "the conventional fee covers at least the grace actions",
    );
}

fn check_transparent_accessors(tx: &Transaction) {
    let inputs = tx.inputs();
    let outputs = tx.outputs();
    let pq_inputs = tx.pq_inputs();
    let pq_outputs = tx.pq_outputs();
    assert_eq!(pq_inputs.len(), tx.pq_spent_outpoints().count());
    assert_eq!(pq_inputs.len(), tx.pq_unlock_scripts().count());
    assert_eq!(pq_outputs.len(), tx.pq_output_count());
    assert_eq!(
        tx.has_pq_transparent_data(),
        !pq_inputs.is_empty() || !pq_outputs.is_empty(),
    );
    assert_eq!(
        tx.has_transparent_inputs(),
        !inputs.is_empty() || !pq_inputs.is_empty(),
    );
    assert_eq!(
        tx.has_transparent_outputs(),
        !outputs.is_empty() || !pq_outputs.is_empty(),
    );
}

fn drive_shielded_and_consensus_checks(tx: &Transaction, nu: NetworkUpgrade) {
    let _ = (tx.lock_time(), tx.expiry_height(), tx.version_group_id());
    let _ = (tx.is_coinbase(), tx.coinbase_height());
    let _ = (tx.sapling_nullifiers().count(), tx.sapling_value_balance());
    let _ = (tx.orchard_nullifiers().count(), tx.orchard_value_balance());
    let _ = (
        tx.ironwood_nullifiers().count(),
        tx.ironwood_value_balance(),
    );
    let _ = tx.nsm_value_balance();
    let _ = (
        tx.orchard_proof_size_is_canonical(),
        tx.ironwood_proof_size_is_canonical(),
    );

    let _ = tx.check_v7_consensus_rules();
    let _ = check::sapling_value_balance_non_negative(tx, nu);
    let _ = check::coinbase_sapling_outputs_empty(tx, nu);
    let _ = check::spend_conflicts(tx);
    let _ = check::has_enough_orchard_flags(tx);
    let _ = check::has_enough_ironwood_flags(tx);
}

/// Checks `SigHasher`'s mapping from positions to V7 signature contexts against
/// `V7SighashData`, and its rejection of mismatched spent coins.
fn check_sighash_wrapper(tx: &Transaction, zp_tx: &zp_tx::Transaction) {
    let nu = tx
        .network_upgrade()
        .expect("V7 transaction has known NetworkUpgrade");
    let spent = build_synthetic_spent(tx);

    check_sighash_negative_cases(tx, nu, &spent);

    let zebra_hasher = SigHasher::new(tx, nu, Arc::clone(&spent.legacy), Arc::clone(&spent.pq));
    let zp_ctx = build_zp_signing_context(zp_tx, &spent);
    let zp_sighash_data = V7SighashData::from_transaction(zp_tx.deref(), &(), &zp_ctx);

    match (zebra_hasher, zp_sighash_data) {
        (Ok(hasher), Ok(zp_data)) => {
            assert_eq!(
                *zp_data.txid().as_ref(),
                tx.hash().0,
                "V7SighashData::txid must match Transaction::hash",
            );
            if !tx.is_coinbase() {
                check_transparent_sighashes(&hasher, &zp_data, spent.legacy.len());
            }
            check_pq_sighashes(&hasher, &zp_data, spent.pq.len());
            check_shielded_sighashes(&hasher, zp_tx, &zp_data);
        }
        (Err(_), Err(_)) => {}
        (Ok(_), Err(zp_err)) => {
            panic!("Zebra SigHasher::new succeeded on V7 tx, but V7SighashData failed: {zp_err:?}");
        }
        (Err(zebra_err), Ok(_)) => {
            assert!(
                has_oversized_v7_positions(tx),
                "V7SighashData succeeded, but Zebra SigHasher::new failed without oversized positions: {zebra_err:?}",
            );
        }
    }
}

fn build_synthetic_spent(tx: &Transaction) -> SyntheticSpent {
    let legacy: Vec<transparent::Output> = if tx.is_coinbase() {
        Vec::new()
    } else {
        (0..tx.inputs().len())
            .map(|i| transparent::Output {
                value: Amount::try_from(1_000_u64 + i as u64).expect("valid amount"),
                lock_script: transparent::Script::new(&[0x51]), // OP_1
            })
            .collect()
    };

    let pq: Vec<(transparent::OutPoint, PqOutput)> = tx
        .pq_spent_outpoints()
        .enumerate()
        .map(|(i, outpoint)| {
            let mut commitment = [0u8; transparent::PQ_COMMITMENT_LEN];
            commitment[0] = (i & 0xff) as u8;
            commitment[1] = ((i >> 8) & 0xff) as u8;
            (
                outpoint,
                PqOutput::new(
                    Amount::try_from(2_000_u64 + i as u64).expect("valid amount"),
                    PqLock {
                        format: PqFormat::ZERO,
                        scheme: PqScheme::BONSAI,
                        commitment,
                    },
                ),
            )
        })
        .collect();

    SyntheticSpent {
        legacy: Arc::new(legacy),
        pq: Arc::new(pq),
    }
}

fn check_sighash_negative_cases(tx: &Transaction, nu: NetworkUpgrade, spent: &SyntheticSpent) {
    assert!(
        tx.sighash(
            nu,
            HashType::ALL,
            Arc::clone(&spent.legacy),
            Arc::clone(&spent.pq),
            None,
        )
        .is_err(),
        "V7 Transaction::sighash with None input must return Err",
    );

    assert!(
        SigHasher::new(
            tx,
            NetworkUpgrade::Nu6_1,
            Arc::clone(&spent.legacy),
            Arc::clone(&spent.pq),
        )
        .is_err(),
        "SigHasher::new with pre-NU8 upgrade on V7 tx must return Err",
    );

    if spent.pq.is_empty() {
        return;
    }

    let mut wrong_pq = (*spent.pq).clone();
    wrong_pq[0].0.index = wrong_pq[0].0.index.wrapping_add(1);
    assert!(
        SigHasher::new(tx, nu, Arc::clone(&spent.legacy), Arc::new(wrong_pq)).is_err(),
        "SigHasher::new with mismatched PQ spent outpoint must return Err",
    );

    let short_pq = spent.pq[..spent.pq.len() - 1].to_vec();
    assert!(
        SigHasher::new(tx, nu, Arc::clone(&spent.legacy), Arc::new(short_pq)).is_err(),
        "SigHasher::new with too few PQ spent outputs must return Err",
    );
}

fn build_zp_signing_context(
    zp_tx: &zp_tx::Transaction,
    spent: &SyntheticSpent,
) -> TransparentSigningContext<Zatoshis> {
    let zp_legacy = zp_tx
        .transparent_bundle()
        .map(|b| b.vin())
        .unwrap_or_default()
        .iter()
        .zip(spent.legacy.iter())
        .map(|(vin, out)| {
            (
                vin.prevout().clone(),
                zcash_transparent::bundle::TxOut::new(
                    Zatoshis::from_nonnegative_i64(out.value.into()).expect("valid zatoshis"),
                    zcash_transparent::address::Script::from(&out.lock_script),
                ),
            )
        })
        .collect();

    let zp_pq = spent
        .pq
        .iter()
        .map(|(op, coin)| {
            (
                zcash_transparent::bundle::OutPoint::new(op.hash.0, op.index),
                zp_pq::Output::try_from(*coin).expect("valid synthetic PQ coin"),
            )
        })
        .collect();

    TransparentSigningContext::new(zp_legacy, zp_pq)
}

fn check_transparent_sighashes(hasher: &SigHasher, zp_data: &V7SighashData, count: usize) {
    for index in 0..count {
        let zebra_sh = hasher.sighash(HashType::ALL, Some((index, vec![0x51])));
        let zp_sh = zp_data
            .signature_hash(&V7SignatureContext::Transparent { index })
            .expect("V7SighashData must compute transparent input sighash");
        assert_eq!(
            zebra_sh.0,
            *zp_sh.as_ref(),
            "V7 transparent sighash mismatch at input {index}",
        );
    }
}

fn check_pq_sighashes(hasher: &SigHasher, zp_data: &V7SighashData, count: usize) {
    for index in 0..count {
        let zebra_sh = hasher
            .v7_pq_input_sighash(index)
            .expect("SigHasher must compute PQ input sighash for valid index");
        let zp_sh = zp_data
            .signature_hash(&V7SignatureContext::Pq { index })
            .expect("V7SighashData must compute PQ input sighash");
        assert_eq!(
            zebra_sh.0,
            *zp_sh.as_ref(),
            "V7 PQ input sighash mismatch at input {index}",
        );
    }
    assert!(
        hasher.v7_pq_input_sighash(count).is_none(),
        "out-of-bounds PQ input index must return None",
    );
}

fn collect_bundle_sighashes(
    zp_data: &V7SighashData,
    count: usize,
    item_ctx: impl Fn(usize) -> V7SignatureContext,
    binding_ctx: V7SignatureContext,
) -> (Vec<SigHash>, SigHash) {
    let items = (0..count)
        .map(|index| {
            SigHash(
                *zp_data
                    .signature_hash(&item_ctx(index))
                    .expect("bundle item sighash")
                    .as_ref(),
            )
        })
        .collect();
    let binding = SigHash(
        *zp_data
            .signature_hash(&binding_ctx)
            .expect("bundle binding sighash")
            .as_ref(),
    );
    (items, binding)
}

fn check_shielded_sighashes(
    hasher: &SigHasher,
    zp_tx: &zp_tx::Transaction,
    zp_data: &V7SighashData,
) {
    let zp_sapling = zp_tx.sapling_bundle().map(|bundle| {
        collect_bundle_sighashes(
            zp_data,
            bundle.shielded_spends().len(),
            |index| V7SignatureContext::SaplingSpend { index },
            V7SignatureContext::SaplingBinding,
        )
    });
    assert_eq!(
        hasher.v7_sapling_sighashes(),
        zp_sapling,
        "V7 Sapling sighashes mismatch between Zebra and zcash_primitives",
    );

    let zp_orchard = zp_tx.orchard_bundle().map(|bundle| {
        collect_bundle_sighashes(
            zp_data,
            bundle.actions().len(),
            |index| V7SignatureContext::OrchardAction { index },
            V7SignatureContext::OrchardBinding,
        )
    });
    assert_eq!(
        hasher.v7_orchard_sighashes(),
        zp_orchard,
        "V7 Orchard sighashes mismatch between Zebra and zcash_primitives",
    );

    let zp_ironwood = zp_tx.ironwood_bundle().map(|bundle| {
        collect_bundle_sighashes(
            zp_data,
            bundle.actions().len(),
            |index| V7SignatureContext::IronwoodAction { index },
            V7SignatureContext::IronwoodBinding,
        )
    });
    assert_eq!(
        hasher.v7_ironwood_sighashes(),
        zp_ironwood,
        "V7 Ironwood sighashes mismatch between Zebra and zcash_primitives",
    );
}

/// Zebra additionally rejects V7 transactions with more than 65,536 inputs or actions in a bundle.
fn has_oversized_v7_positions(tx: &Transaction) -> bool {
    [
        tx.inputs().len(),
        tx.pq_inputs().len(),
        tx.sapling_spends_count(),
        tx.orchard_actions().count(),
        tx.ironwood_actions().count(),
    ]
    .into_iter()
    .any(|count| count > (1 << 16))
}

#[cfg(test)]
mod tests {
    use super::*;
    use zebra_chain::block::Height;
    use zebra_chain::parameters::Network;
    use zebra_chain::transaction::{LockTime, PqSigningKey, TransparentSigningKey};

    #[test]
    fn checks_v7_coinbases() {
        let net = Network::new_default_testnet();
        let height = Height(4_726_000);

        let coinbase = Transaction::smallest_v7_coinbase(&net, height).unwrap();
        assert_eq!(
            check_v7_transaction(&coinbase.zcash_serialize_to_vec().unwrap()),
            Outcome::V7Checked
        );

        let pq_key = PqSigningKey::from_seed(&[0x42; PqSigningKey::SEED_BYTES]);
        let pq_coinbase = Transaction::test_v7_coinbase_with_pq_outputs(
            &net,
            height,
            Vec::new(),
            vec![PqOutput::new(
                Amount::try_from(10_000_u64).unwrap(),
                pq_key.lock(),
            )],
        )
        .unwrap();
        assert_eq!(
            check_v7_transaction(&pq_coinbase.zcash_serialize_to_vec().unwrap()),
            Outcome::V7Checked
        );
    }

    #[test]
    fn checks_mixed_legacy_and_pq_transaction_with_trailing_bytes() {
        let pq_key = PqSigningKey::from_seed(&[0x11; PqSigningKey::SEED_BYTES]);
        let tx = Transaction::test_v7(
            vec![transparent::Input::PrevOut {
                outpoint: transparent::OutPoint {
                    hash: Hash([0x33; 32]),
                    index: 0,
                },
                unlock_script: transparent::Script::new(&[0x51]),
                sequence: u32::MAX,
            }],
            vec![transparent::Output {
                value: Amount::try_from(500_u64).unwrap(),
                lock_script: transparent::Script::new(&[0x52]),
            }],
            vec![transparent::PqInput {
                outpoint: transparent::OutPoint {
                    hash: Hash([0x22; 32]),
                    index: 1,
                },
                sequence: u32::MAX - 1,
                unlock_script: transparent::Script::new(&[0x01, 0x51]),
            }],
            vec![PqOutput::new(
                Amount::try_from(1_500_u64).unwrap(),
                pq_key.lock(),
            )],
            LockTime::Height(Height(4_726_000)),
            Height(4_726_100),
        );
        let mut bytes = tx.zcash_serialize_to_vec().unwrap();
        assert_eq!(check_v7_transaction(&bytes), Outcome::V7Checked);

        // Both parsers must stop at the same offset.
        bytes.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(check_v7_transaction(&bytes), Outcome::V7Checked);
    }

    #[test]
    fn checks_signed_transparent_v7_with_zip233_removal() {
        let net = Network::new_default_testnet();
        let key = TransparentSigningKey::from_secret_bytes([0x01; 32]).unwrap();
        let addr = key.address(net.kind());
        let tx = Transaction::signed_transparent_v7_with_zip233(
            &net,
            Height(4_726_000),
            &key,
            &[(
                transparent::OutPoint {
                    hash: Hash([0x55; 32]),
                    index: 0,
                },
                transparent::Output {
                    value: Amount::try_from(100_000_u64).unwrap(),
                    lock_script: addr.script(),
                },
            )],
            &[(addr, Amount::try_from(10_000_u64).unwrap())],
            Amount::try_from(5_000_u64).unwrap(),
        )
        .unwrap();
        assert_eq!(
            check_v7_transaction(&tx.zcash_serialize_to_vec().unwrap()),
            Outcome::V7Checked
        );
    }

    #[test]
    fn rejects_truncated_and_pre_nu8_v7_without_panicking() {
        assert_eq!(check_v7_transaction(&[]), Outcome::Rejected);
        assert_eq!(check_v7_transaction(&V7_HEADER), Outcome::Rejected);

        // A pre-Overwinter version 7 header isn't V7.
        let mut pre_overwinter = vec![0x07, 0x00, 0x00, 0x00];
        pre_overwinter.extend_from_slice(&[0x00; 32]);
        let _ = check_v7_transaction(&pre_overwinter);

        // A V7 transaction with the NU6.1 branch ID.
        let net = Network::new_default_testnet();
        let coinbase = Transaction::smallest_v7_coinbase(&net, Height(4_726_000)).unwrap();
        let mut bytes = coinbase.zcash_serialize_to_vec().unwrap();
        bytes[8..12].copy_from_slice(&0x4dec_4df0_u32.to_le_bytes());
        assert_eq!(check_v7_transaction(&bytes), Outcome::Rejected);
    }

    /// Found by a 2.1 million execution run of an earlier version of this oracle, which
    /// panicked on it. The transaction has an unregistered bundle variant above Zebra's
    /// `CompactSize` limit: Zebra's framer rejects it, and `zcash_primitives` parses it but
    /// rejects it under the V7 consensus rules, so this is not a divergence.
    #[test]
    fn oversized_unregistered_bundle_variant_is_not_a_divergence() {
        let bytes: &[u8] = &[
            0x07, 0x00, 0x00, 0x80, 0x20, 0xa3, 0x87, 0x87, 0x92, 0x30, 0xe1, 0x42, 0x68, 0x1d,
            0x48, 0x00, 0x03, 0x00, 0xfe, 0xff, 0xff, 0xff, 0x00, 0xe0, 0x2e, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00, 0x27, 0x00, 0x00, 0x00, 0x00, 0x57,
            0x06, 0x00, 0xf0, 0xd8, 0xff, 0xfa, 0xf8, 0x00, 0x00, 0x00, 0x00,
        ];
        let zp_tx = zp_tx::Transaction::read(bytes, BranchId::Nu8).unwrap();
        assert!(zp_tx.check_v7_consensus_rules().is_err());
        assert_eq!(check_v7_transaction(bytes), Outcome::Rejected);
    }
}
