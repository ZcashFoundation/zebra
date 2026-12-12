//! Unspent transparent output data structures and functions.

use std::collections::HashMap;

use crate::{
    block::{self, Block, Height},
    transaction::{self, Transaction},
    transparent,
};

/// An unspent `transparent::Output`, with accompanying metadata.
///
/// A `Utxo` is a legacy coin or a post-quantum (PQ) coin. Both kinds share one UTXO set, so the
/// double-spend checks, the spender index and reorg handling cover both. PQ coins count in the
/// transparent value pool.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(any(test, feature = "proptest-impl"), derive(serde::Serialize))]
pub struct Utxo {
    /// The output itself.
    pub output: transparent::Output,

    // TODO: replace the height and from_coinbase fields with OutputLocation,
    //       and provide lookup/calculation methods for height and from_coinbase
    //
    /// The height at which the output was created.
    pub height: block::Height,
    /// Whether the output originated in a coinbase transaction.
    pub from_coinbase: bool,

    /// What a PQ coin is locked to, or `None` for a legacy coin.
    ///
    /// A PQ coin's `output` holds its value and the [`PQ_COIN_LEGACY_SCRIPT`] placeholder. Only a
    /// PQ input may spend a PQ coin, and only a legacy input a legacy coin.
    ///
    /// The lock is boxed, so that legacy coins, the common case, do not grow to hold it.
    #[cfg_attr(
        any(test, feature = "proptest-impl"),
        serde(skip_serializing_if = "Option::is_none")
    )]
    pub pq_lock: Option<Box<transparent::PqLock>>,
}

// The node keeps many `Utxo`s in memory, so the PQ lock adds only one pointer to every coin.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Utxo>() == 48);

/// The lock script of the [`transparent::Output`] that stands in for a post-quantum coin in code
/// that only reads legacy coins.
///
/// It is a lone `OP_RETURN`, which has no address and which no legacy input can satisfy, so that
/// code fails closed on a PQ coin.
pub const PQ_COIN_LEGACY_SCRIPT: [u8; 1] = [0x6a];

/// A [`Utxo`], and the index of its transaction within its block.
///
/// This extra index is used to check that spends come after outputs,
/// when a new output and its spend are both in the same block.
///
/// The extra index is only used during block verification,
/// so it does not need to be sent to the state.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    any(test, feature = "proptest-impl"),
    derive(proptest_derive::Arbitrary)
)]
//
// TODO: after modifying UTXO to contain an OutputLocation, replace this type with UTXO
pub struct OrderedUtxo {
    /// An unspent transaction output.
    pub utxo: Utxo,
    /// The index of the transaction that created the output, in the block at `height`.
    ///
    /// Used to make sure that transaction can only spend outputs
    /// that were created earlier in the chain.
    ///
    /// Note: this is different from `OutPoint.index`,
    /// which is the index of the output in its transaction.
    pub tx_index_in_block: usize,
}

impl AsRef<Utxo> for Utxo {
    fn as_ref(&self) -> &Utxo {
        self
    }
}

impl AsRef<Utxo> for OrderedUtxo {
    fn as_ref(&self) -> &Utxo {
        &self.utxo
    }
}

impl Utxo {
    /// Create a new legacy UTXO from its fields.
    pub fn new(output: transparent::Output, height: block::Height, from_coinbase: bool) -> Utxo {
        Utxo {
            output,
            height,
            from_coinbase,
            pq_lock: None,
        }
    }

    /// Create a new post-quantum UTXO from a PQ output.
    pub fn new_pq(
        output: transparent::PqOutput,
        height: block::Height,
        from_coinbase: bool,
    ) -> Utxo {
        Utxo {
            output: transparent::Output::new(
                output.value,
                transparent::Script::new(&PQ_COIN_LEGACY_SCRIPT),
            ),
            height,
            from_coinbase,
            pq_lock: Some(Box::new(output.lock)),
        }
    }

    /// Returns `true` if this is a post-quantum coin, which only a PQ input may spend.
    pub fn is_pq(&self) -> bool {
        self.pq_lock.is_some()
    }

    /// Returns the PQ output that created this coin, or `None` for a legacy coin.
    pub fn pq_output(&self) -> Option<transparent::PqOutput> {
        self.pq_lock
            .as_deref()
            .map(|&lock| transparent::PqOutput::new(self.output.value, lock))
    }

    /// Create a new legacy UTXO from an output and its transaction location.
    pub fn from_location(
        output: transparent::Output,
        height: block::Height,
        tx_index_in_block: usize,
    ) -> Utxo {
        // Coinbase transactions are always the first transaction in their block,
        // we check the other consensus rules separately.
        let from_coinbase = tx_index_in_block == 0;

        Utxo::new(output, height, from_coinbase)
    }
}

impl OrderedUtxo {
    /// Create a new ordered UTXO from its fields.
    pub fn new(
        output: transparent::Output,
        height: block::Height,
        tx_index_in_block: usize,
    ) -> OrderedUtxo {
        // Coinbase transactions are always the first transaction in their block,
        // we check the other consensus rules separately.
        let from_coinbase = tx_index_in_block == 0;

        OrderedUtxo {
            utxo: Utxo::new(output, height, from_coinbase),
            tx_index_in_block,
        }
    }

    /// Create a new ordered post-quantum UTXO from a PQ output.
    pub fn new_pq(
        output: transparent::PqOutput,
        height: block::Height,
        tx_index_in_block: usize,
    ) -> OrderedUtxo {
        OrderedUtxo {
            utxo: Utxo::new_pq(output, height, tx_index_in_block == 0),
            tx_index_in_block,
        }
    }

    /// Create a new ordered UTXO from a UTXO and transaction index.
    pub fn from_utxo(utxo: Utxo, tx_index_in_block: usize) -> OrderedUtxo {
        OrderedUtxo {
            utxo,
            tx_index_in_block,
        }
    }
}

/// A restriction that must be checked before spending a transparent output of a
/// coinbase transaction.
///
/// See the function `transparent_coinbase_spend` in `zebra-state` for the
/// consensus rules.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    any(test, feature = "proptest-impl"),
    derive(proptest_derive::Arbitrary)
)]
pub enum CoinbaseSpendRestriction {
    /// The UTXO is spent in a transaction with one or more transparent outputs
    /// on a network where coinbase outputs must not be spent by transactions
    /// with transparent outputs.
    DisallowCoinbaseSpend,

    /// The UTXO is spent in a transaction which only has shielded outputs, or
    /// transactions spending coinbase outputs may have transparent outputs on
    /// this network.
    CheckCoinbaseMaturity {
        /// The height at which the UTXO is spent
        spend_height: block::Height,
    },
}

/// Compute an index of [`Utxo`]s from outpoint and [`OrderedUtxo`] pairs.
pub fn utxos_from_ordered_utxos(
    ordered_utxos: impl IntoIterator<Item = (transparent::OutPoint, OrderedUtxo)>,
) -> HashMap<transparent::OutPoint, Utxo> {
    ordered_utxos
        .into_iter()
        .map(|(outpoint, ordered_utxo)| (outpoint, ordered_utxo.utxo))
        .collect()
}

/// Compute an index of [`transparent::Output`]s, given an index of [`Utxo`]s.
pub fn outputs_from_utxos(
    utxos: HashMap<transparent::OutPoint, Utxo>,
) -> HashMap<transparent::OutPoint, transparent::Output> {
    utxos
        .into_iter()
        .map(|(outpoint, utxo)| (outpoint, utxo.output))
        .collect()
}

/// Compute an index of newly created [`Utxo`]s, given a block and a
/// list of precomputed transaction hashes.
pub fn new_outputs(
    block: &Block,
    transaction_hashes: &[transaction::Hash],
) -> HashMap<transparent::OutPoint, Utxo> {
    utxos_from_ordered_utxos(new_ordered_outputs(block, transaction_hashes))
}

/// Compute an index of newly created [`Utxo`]s, given a block and a
/// list of precomputed transaction hashes.
///
/// This is a test-only function, prefer [`new_outputs`].
#[cfg(any(test, feature = "proptest-impl"))]
pub fn new_outputs_with_height(
    block: &Block,
    height: Height,
    transaction_hashes: &[transaction::Hash],
) -> HashMap<transparent::OutPoint, Utxo> {
    utxos_from_ordered_utxos(new_ordered_outputs_with_height(
        block,
        height,
        transaction_hashes,
    ))
}

/// Compute an index of newly created [`OrderedUtxo`]s, given a block and a
/// list of precomputed transaction hashes.
pub fn new_ordered_outputs(
    block: &Block,
    transaction_hashes: &[transaction::Hash],
) -> HashMap<transparent::OutPoint, OrderedUtxo> {
    let height = block.coinbase_height().expect("block has coinbase height");

    new_ordered_outputs_with_height(block, height, transaction_hashes)
}

/// Compute an index of newly created [`OrderedUtxo`]s, given a block and a
/// list of precomputed transaction hashes.
///
/// This function is intended for use in this module, and in tests.
/// Prefer [`new_ordered_outputs`].
pub fn new_ordered_outputs_with_height(
    block: &Block,
    height: Height,
    transaction_hashes: &[transaction::Hash],
) -> HashMap<transparent::OutPoint, OrderedUtxo> {
    let mut new_ordered_outputs = HashMap::new();

    for (tx_index_in_block, (transaction, hash)) in block
        .transactions
        .iter()
        .zip(transaction_hashes.iter().cloned())
        .enumerate()
    {
        new_ordered_outputs.extend(new_transaction_ordered_outputs(
            transaction,
            hash,
            tx_index_in_block,
            height,
        ));
    }

    new_ordered_outputs
}

/// A transparent output created by a transaction: either a legacy output or a post-quantum (PQ)
/// output.
///
/// Legacy outputs come first at indices `0..transaction.outputs().len()`, followed by PQ outputs
/// at indices `transaction.outputs().len()..`, matching [`new_transaction_ordered_outputs`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreatedOutput {
    /// A legacy transparent output.
    Legacy(transparent::Output),

    /// A post-quantum transparent output.
    Pq(transparent::PqOutput),
}

impl CreatedOutput {
    /// Converts this created output into a [`Utxo`] at `height`.
    pub fn into_utxo(self, height: block::Height, from_coinbase: bool) -> Utxo {
        match self {
            Self::Legacy(output) => Utxo::new(output, height, from_coinbase),
            Self::Pq(output) => Utxo::new_pq(output, height, from_coinbase),
        }
    }

    /// Converts this created output into an [`OrderedUtxo`] at `height` and `tx_index_in_block`.
    pub fn into_ordered_utxo(self, height: block::Height, tx_index_in_block: usize) -> OrderedUtxo {
        match self {
            Self::Legacy(output) => OrderedUtxo::new(output, height, tx_index_in_block),
            Self::Pq(output) => OrderedUtxo::new_pq(output, height, tx_index_in_block),
        }
    }
}

/// Returns the transparent output that `transaction` creates at output index `index`, numbered as
/// [`new_transaction_ordered_outputs`] numbers them: a legacy output, or past the legacy outputs,
/// a post-quantum output. Returns `None` if the transaction has no such output.
pub fn created_output(transaction: &Transaction, index: u32) -> Option<CreatedOutput> {
    let index = usize::try_from(index).ok()?;
    let outputs = transaction.outputs();

    match outputs.get(index) {
        Some(output) => Some(CreatedOutput::Legacy(output.clone())),
        None => transaction
            .pq_outputs()
            .get(index - outputs.len())
            .copied()
            .map(CreatedOutput::Pq),
    }
}

/// Returns every transparent output created by `transaction`, paired with its output index:
/// legacy outputs at `0..transaction.outputs().len()`, followed by post-quantum outputs at
/// `transaction.outputs().len()..`.
pub fn created_outputs(transaction: &Transaction) -> impl Iterator<Item = (usize, CreatedOutput)> {
    transaction
        .outputs()
        .into_iter()
        .map(CreatedOutput::Legacy)
        .chain(transaction.pq_outputs().into_iter().map(CreatedOutput::Pq))
        .enumerate()
}

/// Returns the coin that `transaction` creates at output index `index`, numbered as
/// [`new_transaction_ordered_outputs`] numbers them: a legacy output, or past the legacy outputs,
/// a post-quantum output. Returns `None` if the transaction has no such output.
pub fn created_utxo(
    transaction: &Transaction,
    index: u32,
    height: block::Height,
    tx_index_in_block: usize,
) -> Option<OrderedUtxo> {
    created_output(transaction, index)
        .map(|output| output.into_ordered_utxo(height, tx_index_in_block))
}

/// Compute an index of newly created [`OrderedUtxo`]s, given a transaction,
/// its precomputed transaction hash, the transaction's index in its block,
/// and the block's height.
///
/// This function is only for use in this module, and in tests.
pub fn new_transaction_ordered_outputs(
    transaction: &Transaction,
    hash: transaction::Hash,
    tx_index_in_block: usize,
    height: block::Height,
) -> HashMap<transparent::OutPoint, OrderedUtxo> {
    created_outputs(transaction)
        .map(|(index, output)| {
            (
                transparent::OutPoint::from_usize(hash, index),
                output.into_ordered_utxo(height, tx_index_in_block),
            )
        })
        .collect()
}
