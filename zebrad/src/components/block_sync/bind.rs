//! Matches the body that a peer sent to the header that it was asked for.
//!
//! A block hash only covers the header, so a peer can answer with the right header and any
//! transactions. The engine checks that before it keeps a body.

use std::collections::HashSet;

use thiserror::Error;

use zebra_chain::block::{Block, Height};
use zebra_consensus::BlockError;

#[cfg(test)]
mod tests;

/// Why a body doesn't belong to its header. Its sender is to blame.
#[derive(Debug, Error)]
pub enum BindError {
    /// The header doesn't commit to the transactions, or to the height in the coinbase transaction.
    #[error("the header doesn't commit to the transactions: {0}")]
    Body(#[from] BlockError),

    /// A transaction is repeated. The last ones can be repeated without changing the Merkle root.
    #[error("the block contains a transaction twice")]
    RepeatedTransaction,

    /// The coinbase transaction is for another height.
    ///
    /// The header commits to the height in `actual`, if there is one. Then no copy of the block
    /// is valid at `expected`, so the block is wrong, and not only the body that its sender chose.
    #[error("the block has the height {actual:?}, but its header has {expected:?}")]
    Height {
        /// The height of the header on the header chain.
        expected: Height,
        /// The height in the coinbase transaction.
        actual: Option<Height>,
    },
}

/// Checks that the body of `block` is the one that its header commits to, except for its
/// authorizing data, and that the header is at `height` on the header chain.
///
/// From NU5 on, the header commits to the signatures, proofs and scripts too. But that commitment
/// also covers the history of the chain below the block, so it can only be checked once the state
/// has the block's parent.
pub fn bind(block: &Block, height: Height) -> Result<(), BindError> {
    zebra_consensus::body_matches_header(block)?;

    let mut transactions = HashSet::with_capacity(block.transactions.len());
    if !block
        .transactions
        .iter()
        .all(|transaction| transactions.insert(transaction.hash()))
    {
        return Err(BindError::RepeatedTransaction);
    }

    let actual = block.coinbase_height();
    if actual != Some(height) {
        return Err(BindError::Height {
            expected: height,
            actual,
        });
    }

    Ok(())
}
