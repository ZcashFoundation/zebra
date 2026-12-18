//! Hands blocks to the block verifier, and reads its answers.

use std::sync::Arc;

use zebra_chain::block::{self, Block};
use zebra_consensus::{Request, RouterError};

use super::pipeline::Answer;
use crate::BoxError;

#[cfg(test)]
mod tests;

/// The verifier request that checks and commits `block`.
pub fn commit_request(block: Arc<Block>) -> Request {
    Request::Commit(block)
}

/// What the verifier's answer means for the pipeline.
pub fn classify(result: &Result<block::Hash, BoxError>) -> Answer {
    let error = match result {
        Ok(_hash) => return Answer::Committed,
        Err(error) => error,
    };

    match error.downcast_ref::<RouterError>() {
        Some(error) if error.is_duplicate_request() => Answer::Duplicate,
        Some(error) if error.is_auth_commitment_mismatch() => Answer::WrongAuthData,
        // The engine matched the body to its header before it handed the block down. So a body
        // that the verifier can't match to its header is the same in every copy of the block.
        Some(error) if error.rejects_block() || error.is_body_header_mismatch() => Answer::Rejected,
        // This also covers the errors of the services between the engine and the verifier.
        _ => Answer::Failed,
    }
}
