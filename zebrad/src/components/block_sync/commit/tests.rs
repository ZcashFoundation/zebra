//! Tests of the verifier answers.

use zebra_chain::block::{self, Height};
use zebra_consensus::{BlockError, RouterError, VerifyBlockError, VerifyCheckpointError};
use zebra_state as zs;

use super::classify;
use crate::{components::block_sync::pipeline::Answer, BoxError};

#[test]
fn verifier_errors_are_classified() {
    let hash = block::Hash([1; 32]);
    let wrong_auth_data = || {
        zs::CommitBlockError::from(Box::new(zs::ValidateContextError::InvalidBlockCommitment(
            block::CommitmentError::InvalidChainHistoryBlockTxAuthCommitment {
                actual: [1; 32],
                expected: [2; 32],
            },
        )))
    };
    let router = |error: RouterError| -> BoxError { error.into() };

    for (result, answer) in [
        (Ok(hash), Answer::Committed),
        // The state or the verifier has another copy of the block.
        (
            Err(router(
                VerifyCheckpointError::AlreadyVerified {
                    height: Height(1),
                    verified_height: Height(1),
                }
                .into(),
            )),
            Answer::Duplicate,
        ),
        (
            Err(router(
                VerifyCheckpointError::NewerRequest {
                    height: Height(1),
                    hash,
                }
                .into(),
            )),
            Answer::Duplicate,
        ),
        (
            Err(router(
                VerifyBlockError::from(BlockError::AlreadyInChain(hash, zs::KnownBlock::Queue))
                    .into(),
            )),
            Answer::Duplicate,
        ),
        // The body was changed, from either verifier.
        (
            Err(router(VerifyBlockError::Commit(wrong_auth_data()).into())),
            Answer::WrongAuthData,
        ),
        (
            Err(router(
                VerifyCheckpointError::CommitCheckpointVerified(Box::new(
                    zs::CommitCheckpointVerifiedError::from(wrong_auth_data()),
                ))
                .into(),
            )),
            Answer::WrongAuthData,
        ),
        // The block itself is wrong.
        (
            Err(router(
                VerifyBlockError::from(BlockError::WrongTransactionConsensusBranchId).into(),
            )),
            Answer::Rejected,
        ),
        (
            Err(router(
                VerifyBlockError::from(BlockError::DuplicateTransaction).into(),
            )),
            Answer::Rejected,
        ),
        // Nothing is known about the block.
        (
            Err(router(VerifyCheckpointError::QueuedLimit.into())),
            Answer::Failed,
        ),
        (Err("the buffer closed".into()), Answer::Failed),
    ] {
        assert_eq!(classify(&result), answer, "{result:?}");
    }
}
