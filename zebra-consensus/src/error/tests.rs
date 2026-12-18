//! Tests for [`TransactionError`] conversion and mempool misbehaviour scoring.

use super::*;

/// Boxed shielded proof and signature verification errors must keep their concrete type when
/// converted back from a [`BoxError`], so the mempool can assign them a misbehaviour score instead
/// of collapsing them to [`TransactionError::InternalDowncastError`] (score 0). See
/// <https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-2p4c-3q4q-p463>.
#[test]
fn boxed_signature_errors_are_preserved() {
    let ed25519_error: BoxError =
        Box::new(zebra_chain::primitives::ed25519::Error::InvalidSignature);
    assert_eq!(
        TransactionError::from(ed25519_error),
        TransactionError::Ed25519(zebra_chain::primitives::ed25519::Error::InvalidSignature)
    );

    let redjubjub_error: BoxError =
        Box::new(zebra_chain::primitives::redjubjub::Error::InvalidSignature);
    assert_eq!(
        TransactionError::from(redjubjub_error),
        TransactionError::RedJubjub(zebra_chain::primitives::redjubjub::Error::InvalidSignature)
    );

    let redpallas_error: BoxError =
        Box::new(zebra_chain::primitives::reddsa::Error::InvalidSignature);
    assert_eq!(
        TransactionError::from(redpallas_error),
        TransactionError::RedPallas(zebra_chain::primitives::reddsa::Error::InvalidSignature)
    );
}

/// Boxed transparent script verification errors must keep their type when converted back from a
/// [`BoxError`], so that the existing `TransactionError::Script` misbehaviour score applies. See
/// <https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-jq45-ghw5-v37x>.
#[test]
fn boxed_script_errors_are_preserved() {
    let script_error: BoxError = Box::new(zebra_script::Error::ScriptInvalid);
    assert_eq!(
        TransactionError::from(script_error),
        TransactionError::Script(zebra_script::Error::ScriptInvalid)
    );
}

/// Every shielded proof/signature verification failure, and non-canonical Orchard/Ironwood proof
/// sizes, must earn a ban-worthy mempool misbehaviour score, so a peer forcing expensive
/// verification with invalid proofs is disconnected rather than allowed to keep sending. See
/// <https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-2p4c-3q4q-p463>.
#[test]
fn verification_errors_have_high_misbehavior_score() {
    for error in [
        TransactionError::SaplingVerificationFailed,
        TransactionError::Halo2VerificationFailed,
        TransactionError::OrchardProofSize,
        TransactionError::IronwoodProofSize,
        TransactionError::Ed25519(zebra_chain::primitives::ed25519::Error::InvalidSignature),
        TransactionError::RedJubjub(zebra_chain::primitives::redjubjub::Error::InvalidSignature),
        TransactionError::RedPallas(zebra_chain::primitives::reddsa::Error::InvalidSignature),
        TransactionError::Script(zebra_script::Error::ScriptInvalid),
    ] {
        assert_eq!(error.mempool_misbehavior_score(), 100, "{error:?}");
    }
}

/// A V7 transaction that breaks a ZIP 248 rule, has a positive ZIP 233 NSM delta, or states a
/// transparent delta which its spent outputs don't match, is invalid for every node, so the peer
/// that sent it is banned. So is a block whose V7 coinbase transaction states a subsidy, lockbox
/// deposits or fees that are not the block's.
#[test]
fn v7_errors_have_their_misbehavior_scores() {
    use zebra_chain::parameters::subsidy::SubsidyError;

    for (error, score) in [
        (TransactionError::V7ConsensusRule(String::new()), 100),
        (TransactionError::V7NsmAddsValue, 100),
        (TransactionError::SpentValueDeltaMismatch, 100),
        (SubsidyError::CoinbaseSubsidyMismatch.into(), 100),
        (SubsidyError::CoinbaseLockboxDepositsMismatch.into(), 100),
        (SubsidyError::CoinbaseFeesMismatch.into(), 100),
    ] {
        assert_eq!(error.mempool_misbehavior_score(), score, "{error:?}");
    }
}

/// A transaction that breaks a rule for post-quantum (PQ) spends that holds on every chain earns a
/// ban-worthy mempool misbehaviour score.
#[test]
fn pq_spend_errors_have_their_misbehavior_scores() {
    for error in [
        TransactionError::LegacyInputSpendsPqCoin { input_index: 0 },
        TransactionError::PqInputSpendsLegacyCoin { pq_input_index: 0 },
    ] {
        assert_eq!(error.mempool_misbehavior_score(), 100, "{error:?}");
    }
}

/// Internal double-spends (duplicate transparent outpoints or shielded nullifiers within a single
/// transaction) and expiry heights above `MAX_EXPIRY_HEIGHT` are consensus-invalid on every chain
/// and network upgrade, so they earn a ban-worthy misbehaviour score. Mempool rejections for an
/// unsupported transaction version or exceeding the per-block ZIP 218 shielded action budget stay
/// unpenalized (`0`).
#[test]
fn spend_conflict_and_max_expiry_errors_have_high_misbehavior_score() {
    use zebra_chain::{parameters::NetworkUpgrade, transaction};

    let orchard_nullifier =
        orchard::Nullifier::try_from([0; 32]).expect("zero is a valid Orchard nullifier");
    let tx_hash = transaction::Hash([0; 32]);

    for error in [
        TransactionError::DuplicateTransparentSpend(transparent::OutPoint {
            hash: tx_hash,
            index: 0,
        }),
        TransactionError::DuplicateSproutNullifier(sprout::Nullifier(zebra_chain::fmt::HexDebug(
            [0; 32],
        ))),
        TransactionError::DuplicateSaplingNullifier(sapling::Nullifier(
            zebra_chain::fmt::HexDebug([0; 32]),
        )),
        TransactionError::DuplicateOrchardNullifier(orchard_nullifier),
        TransactionError::DuplicateIronwoodNullifier(ironwood::Nullifier::from(orchard_nullifier)),
        TransactionError::MaximumExpiryHeight {
            expiry_height: block::Height::MAX,
            is_coinbase: false,
            block_height: block::Height(1),
            transaction_hash: tx_hash,
        },
    ] {
        assert_eq!(error.mempool_misbehavior_score(), 100, "{error:?}");
    }

    assert_eq!(
        TransactionError::UnsupportedByNetworkUpgrade(4, NetworkUpgrade::Nu8)
            .mempool_misbehavior_score(),
        0,
    );
    assert_eq!(
        TransactionError::TooManyShieldedActions {
            pool: "Orchard actions",
            count: 331,
            limit: 330,
        }
        .mempool_misbehavior_score(),
        0,
    );
}

/// A block can be unacceptable although its sender isn't punished.
#[test]
fn rejected_transactions_are_not_scored_by_the_same_rule() {
    let frozen = TransactionError::FrozenShieldedPool {
        pool: zebra_chain::shielded_pool::ShieldedPool::Orchard,
        freeze_height: zebra_chain::block::Height(1),
    };

    for (error, rejects_block, score) in [
        (frozen, true, 0),
        (TransactionError::WrongVersion, true, 100),
        // The output can still arrive.
        (TransactionError::TransparentInputNotFound, false, 0),
        // The mempool's own limits don't apply to blocks.
        (TransactionError::NonStandardInputs, false, 0),
        (TransactionError::Other("unexpected".to_string()), false, 0),
    ] {
        assert_eq!(error.rejects_block(), rejects_block, "{error:?}");
        assert_eq!(error.mempool_misbehavior_score(), score, "{error:?}");
        assert_eq!(
            BlockError::Transaction(error).rejects_block(),
            rejects_block
        );
    }
}
