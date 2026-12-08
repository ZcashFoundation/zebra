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
/// ban-worthy mempool misbehaviour score. Whether the coin of a PQ input is in the best chain
/// depends on the tip, so a peer can relay that transaction honestly.
#[test]
fn pq_spend_errors_have_their_misbehavior_scores() {
    for error in [
        TransactionError::LegacyInputSpendsPqCoin { input_index: 0 },
        TransactionError::PqInputSpendsLegacyCoin { pq_input_index: 0 },
    ] {
        assert_eq!(error.mempool_misbehavior_score(), 100, "{error:?}");
    }

    assert_eq!(
        TransactionError::PqInputNotInBestChain { pq_input_index: 0 }.mempool_misbehavior_score(),
        0
    );
}
