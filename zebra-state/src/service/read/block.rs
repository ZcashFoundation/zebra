//! Shared block, header, and transaction reading code.
//!
//! In the functions in this module:
//!
//! The block write task commits blocks to the finalized state before updating
//! `chain` or `non_finalized_state` with a cached copy of the non-finalized chains
//! in `NonFinalizedState.chain_set`. Then the block commit task can
//! commit additional blocks to the finalized state after we've cloned the
//! `chain` or `non_finalized_state`.
//!
//! This means that some blocks can be in both:
//! - the cached [`Chain`] or [`NonFinalizedState`], and
//! - the shared finalized [`ZebraDb`] reference.

use std::{collections::HashMap, sync::Arc};

use chrono::{DateTime, Utc};

use zebra_chain::{
    block::{self, Block, Height, SerializedBlock, MAX_BLOCK_BYTES},
    block_info::BlockInfo,
    serialization::ZcashSerialize as _,
    transaction::{self, SerializedTransaction, Transaction},
    transparent::{self, Utxo},
};

use crate::{
    constants::MAX_RAW_BLOCKS_RESULTS,
    response::{AnyTx, MinedTx},
    service::{
        finalized_state::ZebraDb,
        non_finalized_state::{Chain, NonFinalizedState},
        read::{find, tip},
    },
    BlockReadError, BoxError, HashOrHeight, ReadResponse,
};

#[cfg(feature = "indexer")]
use crate::request::Spend;

/// Returns the [`Block`] with [`block::Hash`] or
/// [`Height`], if it exists in the non-finalized `chains` or finalized `db`.
///
/// Returns an error if primary data is incomplete. An incomplete secondary view returns `None`.
pub fn any_block<'a, C: AsRef<Chain> + 'a>(
    mut chains: impl Iterator<Item = &'a C>,
    db: &ZebraDb,
    hash_or_height: HashOrHeight,
) -> Result<Option<Arc<Block>>, BlockReadError> {
    // # Correctness
    //
    // Since blocks are the same in the finalized and non-finalized state, we
    // check the most efficient alternative first. (`chain` is always in memory,
    // but `db` stores blocks on disk, with a memory cache.)
    chains
        .find_map(|c| c.as_ref().block(hash_or_height))
        .map(|contextual| contextual.block.clone())
        .map_or_else(|| db.block(hash_or_height), |block| Ok(Some(block)))
}

/// Returns the [`Block`] with [`block::Hash`] or
/// [`Height`], if it exists in the non-finalized `chain` or finalized `db`.
///
/// Returns an error if primary data is incomplete. An incomplete secondary view returns `None`.
pub fn block<C>(
    chain: Option<C>,
    db: &ZebraDb,
    hash_or_height: HashOrHeight,
) -> Result<Option<Arc<Block>>, BlockReadError>
where
    C: AsRef<Chain>,
{
    any_block(chain.iter(), db, hash_or_height)
}

/// Returns the [`Block`] with [`block::Hash`] or
/// [`Height`], if it exists in the non-finalized `chain` or finalized `db`.
///
/// Returns an error if primary data is incomplete. An incomplete secondary view returns `None`.
pub fn block_and_size<C>(
    chain: Option<C>,
    db: &ZebraDb,
    hash_or_height: HashOrHeight,
) -> Result<Option<(Arc<Block>, usize)>, BlockReadError>
where
    C: AsRef<Chain>,
{
    // # Correctness
    //
    // Since blocks are the same in the finalized and non-finalized state, we
    // check the most efficient alternative first. (`chain` is always in memory,
    // but `db` stores blocks on disk, with a memory cache.)
    chain
        .as_ref()
        .and_then(|chain| chain.as_ref().block(hash_or_height))
        .map(|contextual| {
            let size = contextual.block.zcash_serialize_to_vec().unwrap().len();
            (contextual.block.clone(), size)
        })
        .map_or_else(
            || db.block_and_size(hash_or_height),
            |block| Ok(Some(block)),
        )
}

/// Returns the serialized [`Block`] with [`block::Hash`] or
/// [`Height`], if it exists in the non-finalized `chain` or finalized `db`.
pub fn raw_block<C>(
    chain: Option<C>,
    db: &ZebraDb,
    hash_or_height: HashOrHeight,
) -> Result<Option<SerializedBlock>, BlockReadError>
where
    C: AsRef<Chain>,
{
    // Non-finalized blocks have no stored bytes, so they are serialized from memory.
    if let Some(contextual) = chain
        .as_ref()
        .and_then(|chain| chain.as_ref().block(hash_or_height))
    {
        return Ok(Some(SerializedBlock::from(contextual.block.as_ref())));
    }

    db.serialized_block(hash_or_height)
}

/// Returns contiguous finalized blocks from `start`, for
/// [`ReadRequest::RawBlocksByHeightRange`](crate::ReadRequest::RawBlocksByHeightRange): at most
/// `count`, [`MAX_RAW_BLOCKS_RESULTS`], and `max_bytes` unless the first block is larger.
#[allow(clippy::unwrap_in_result)]
pub fn raw_blocks_by_height_range(
    db: &ZebraDb,
    start: Height,
    count: u32,
    max_bytes: u64,
) -> Result<Vec<(Height, SerializedBlock)>, BlockReadError> {
    let count = usize::try_from(count.min(MAX_RAW_BLOCKS_RESULTS))
        .expect("Zebra only supports 32-bit or wider usize");
    let mut blocks = Vec::new();
    let mut bytes = 0;
    // Read the tip first, so a block committed during the reads isn't mistaken for a missing one.
    let Some(tip) = db.finalized_tip_height() else {
        return Ok(blocks);
    };
    for height in (start.0..=tip.0).take(count).map(Height) {
        // Stop before reading a block that might not fit.
        if !blocks.is_empty() && bytes + MAX_BLOCK_BYTES > max_bytes {
            break;
        }
        match db.serialized_block(height.into()) {
            Ok(Some(block)) => {
                // A `usize` length always fits in a `u64` on the platforms Zebra supports.
                bytes += block.as_ref().len() as u64;
                blocks.push((height, block));
            }
            // A secondary can see the tip before the rest of its blocks.
            Ok(None) if db.is_read_only() => break,
            Ok(None) if blocks.is_empty() => return Err(BlockReadError::CorruptBlock { height }),
            Ok(None) => break,
            // Fail only at `start`, so the caller keeps the blocks before a missing
            // one and gets the error when it requests that height next.
            Err(error) if blocks.is_empty() => return Err(error),
            Err(_) => break,
        }
    }

    Ok(blocks)
}

/// Returns the [`block::Header`] with [`block::Hash`] or
/// [`Height`], if it exists in the non-finalized `chain` or finalized `db`.
pub fn block_header<C>(
    chain: Option<C>,
    db: &ZebraDb,
    hash_or_height: HashOrHeight,
) -> Option<Arc<block::Header>>
where
    C: AsRef<Chain>,
{
    // # Correctness
    //
    // Since blocks are the same in the finalized and non-finalized state, we
    // check the most efficient alternative first. (`chain` is always in memory,
    // but `db` stores blocks on disk, with a memory cache.)
    chain
        .as_ref()
        .and_then(|chain| chain.as_ref().block(hash_or_height))
        .map(|contextual| contextual.block.header.clone())
        .or_else(|| db.block_header(hash_or_height))
}

/// Returns the [`ReadResponse::BlockHeader`] for `hash_or_height` from `best_chain` or `db`.
pub(crate) fn block_header_response<C>(
    best_chain: Option<C>,
    db: &ZebraDb,
    hash_or_height: HashOrHeight,
) -> Result<ReadResponse, BoxError>
where
    C: AsRef<Chain> + Clone,
{
    let height = hash_or_height
        .height_or_else(|hash| find::height_by_hash(best_chain.clone(), db, hash))
        .ok_or_else(|| BoxError::from("block hash or height not found"))?;

    let hash = hash_or_height
        .hash_or_else(|height| find::hash_by_height(best_chain.clone(), db, height))
        .ok_or_else(|| BoxError::from("block hash or height not found"))?;

    let next_height = height.next()?;
    let next_block_hash = find::hash_by_height(best_chain.clone(), db, next_height);

    let header = block_header(best_chain, db, height.into()).ok_or_else(|| {
        if db.is_read_only() {
            BoxError::from("block hash or height not found")
        } else {
            BoxError::from(BlockReadError::CorruptBlock { height })
        }
    })?;

    Ok(ReadResponse::BlockHeader {
        header,
        hash,
        height,
        next_block_hash,
    })
}

/// Returns the [`Transaction`] with [`transaction::Hash`], if it exists in the
/// non-finalized `chain` or finalized `db`.
fn transaction<C>(
    chain: Option<C>,
    db: &ZebraDb,
    hash: transaction::Hash,
) -> Option<(Arc<Transaction>, Height, DateTime<Utc>)>
where
    C: AsRef<Chain>,
{
    // # Correctness
    //
    // Since transactions are the same in the finalized and non-finalized state,
    // we check the most efficient alternative first. (`chain` is always in
    // memory, but `db` stores transactions on disk, with a memory cache.)
    chain
        .and_then(|chain| {
            chain
                .as_ref()
                .transaction(hash)
                .map(|(tx, height, time)| (tx.clone(), height, time))
        })
        .or_else(|| db.transaction(hash))
}

/// Returns a [`MinedTx`] for a [`Transaction`] with [`transaction::Hash`],
/// if one exists in the non-finalized `chain` or finalized `db`.
pub fn mined_transaction<C>(
    chain: Option<C>,
    db: &ZebraDb,
    hash: transaction::Hash,
) -> Option<MinedTx>
where
    C: AsRef<Chain>,
{
    // # Correctness
    //
    // It is ok to do this lookup in two different calls. Finalized state updates
    // can only add overlapping blocks, and hashes are unique.
    let chain = chain.as_ref();

    let (tx, height, time) = transaction(chain, db, hash)?;
    let (tip_height, tip_hash) = tip(chain, db)?;
    let confirmations = 1 + tip_height.0 - height.0;

    Some(MinedTx::new(tx, height, confirmations, time, tip_hash))
}

/// Returns the transparent outputs spent by the non-coinbase legacy and post-quantum inputs of the
/// block with `hash_or_height`, keyed by the [`OutPoint`](transparent::OutPoint) that spends them,
/// if the block exists in the non-finalized `chain` or finalized `db`.
///
/// Used by the `getblock` RPC at verbosity 3 to fill in each input's prevout and the
/// transaction fee.
///
/// Returns an error if primary data is incomplete. An incomplete secondary view returns `None`.
///
/// # Correctness
///
/// The block and all of its spent outputs are read from the same `chain`/`db` snapshot, so the
/// prevouts are consistent with the block.
///
/// A spent output that cannot be found (for example, an input of a side-chain block that spends
/// an output not in the best chain) is omitted from the map. Callers must treat a missing
/// outpoint as "prevout unknown", not as an error.
///
/// Coinbase transactions spend no outputs, so they contribute nothing to the map.
///
/// # Performance
///
/// Spent outputs are deleted from the finalized UTXO set, so an output already spent in the
/// finalized chain is recovered by reading its whole parent transaction. Each distinct parent
/// transaction is read at most once, so this is `O(distinct spent parent transactions)` reads —
/// the same cost as resolving the prevouts individually, but in a single state request under one
/// snapshot.
///
/// UTXO lookups only help for a non-finalized block: its spent outputs are still in the
/// non-finalized chain's created UTXOs or the finalized UTXO set. A finalized block skips them
/// and reads the parent transactions directly.
pub fn spent_outputs_for_block<C>(
    chain: Option<C>,
    db: &ZebraDb,
    hash_or_height: HashOrHeight,
) -> Result<Option<HashMap<transparent::OutPoint, Utxo>>, BlockReadError>
where
    C: AsRef<Chain>,
{
    let chain = chain.as_ref();
    let Some(block) = block(chain, db, hash_or_height)? else {
        return Ok(None);
    };

    // The finalized tip can only advance between these reads, which can only turn a UTXO hit
    // into a parent read, never the reverse.
    let is_finalized = match (block.coinbase_height(), db.finalized_tip_height()) {
        (Some(height), Some(finalized_tip)) => height <= finalized_tip,
        _ => false,
    };

    let mut spent_outputs = HashMap::new();

    // Outpoints missing from the UTXO set, grouped by parent so each parent is read once,
    // used, and dropped before the next one is read.
    let mut by_parent: HashMap<transaction::Hash, Vec<transparent::OutPoint>> = HashMap::new();

    for tx in block.transactions.iter().filter(|tx| !tx.is_coinbase()) {
        for outpoint in tx.spent_outpoints() {
            let unspent = if is_finalized {
                None
            } else {
                utxo(chain, db, outpoint)
            };
            if let Some(utxo) = unspent {
                spent_outputs.insert(outpoint, utxo);
            } else {
                by_parent.entry(outpoint.hash).or_default().push(outpoint);
            }
        }
    }

    for (parent_hash, outpoints) in by_parent {
        let Some((parent_tx, height, _)) = transaction(chain, db, parent_hash) else {
            continue;
        };
        let from_coinbase = parent_tx.is_coinbase();

        // Post-quantum outputs follow the legacy outputs, as in `transparent::created_utxo`.
        // Each list is converted once per parent, not once per spend.
        let outputs = parent_tx.outputs();
        let pq_outputs = parent_tx.pq_outputs();
        for outpoint in outpoints {
            let index = outpoint.index as usize;
            let utxo = match outputs.get(index) {
                Some(output) => Utxo::new(output.clone(), height, from_coinbase),
                None => match pq_outputs.get(index - outputs.len()) {
                    Some(output) => Utxo::new_pq(*output, height, from_coinbase),
                    None => continue,
                },
            };
            spent_outputs.insert(outpoint, utxo);
        }
    }

    Ok(Some(spent_outputs))
}

/// Returns a [`AnyTx`] for a [`Transaction`] with [`transaction::Hash`],
/// if one exists in any chain in `chains` or finalized `db`.
/// The first chain in `chains` must be the best chain.
pub fn any_transaction<'a>(
    chains: impl Iterator<Item = &'a Arc<Chain>>,
    db: &ZebraDb,
    hash: transaction::Hash,
) -> Option<AnyTx> {
    // # Correctness
    //
    // It is ok to do this lookup in multiple different calls. Finalized state updates
    // can only add overlapping blocks, and hashes are unique.
    //
    // Capture the best chain tip before searching, not inside the search closure.
    // The closure only runs when the tx is found in a non-finalized chain; if the tx
    // is only in the finalized DB, the closure never fires and best_chain would stay
    // None, causing tip_height to undercount confirmations by ~MAX_BLOCK_REORG_HEIGHT.
    // See <https://github.com/ZcashFoundation/zebra/issues/10470>.
    // peekable() reads the first element without consuming it, so the iterator can
    // still be used in find_map below.
    let mut chains = chains.peekable();
    let best_chain = chains.peek().copied();
    let (tx, height, time, in_best_chain, containing_chain) = chains
        .enumerate()
        .find_map(|(i, chain)| {
            chain
                .as_ref()
                .transaction(hash)
                .map(|(tx, height, time)| (tx.clone(), height, time, i == 0, Some(chain)))
        })
        .or_else(|| {
            db.transaction(hash)
                .map(|(tx, height, time)| (tx.clone(), height, time, true, None))
        })?;

    if in_best_chain {
        let (tip_height, tip_hash) = tip(best_chain, db)?;
        let confirmations = 1 + tip_height.0 - height.0;
        Some(AnyTx::Mined(MinedTx::new(
            tx,
            height,
            confirmations,
            time,
            tip_hash,
        )))
    } else {
        let block_hash = containing_chain?.block(height.into())?.hash;
        Some(AnyTx::Side((tx, block_hash)))
    }
}

/// Returns the serialized [`Transaction`] with [`transaction::Hash`], if it exists in any
/// chain in `chains` or the finalized `db`.
pub fn any_raw_transaction<'a>(
    mut chains: impl Iterator<Item = &'a Arc<Chain>>,
    db: &ZebraDb,
    hash: transaction::Hash,
) -> Result<Option<SerializedTransaction>, BlockReadError> {
    // Non-finalized transactions have no stored bytes, so they are serialized from memory.
    match chains.find_map(|chain| chain.transaction(hash)) {
        Some((tx, _height, _time)) => Ok(Some(SerializedTransaction::from(tx.as_ref()))),
        None => db.serialized_transaction(hash),
    }
}

/// Returns the [`transaction::Hash`]es for the block with `hash_or_height`,
/// if it exists in the non-finalized `chain` or finalized `db`.
///
/// The returned hashes are in block order.
///
/// Returns `None` if the block is not found.
pub fn transaction_hashes_for_block<C>(
    chain: Option<C>,
    db: &ZebraDb,
    hash_or_height: HashOrHeight,
) -> Option<Arc<[transaction::Hash]>>
where
    C: AsRef<Chain>,
{
    // # Correctness
    //
    // Since blocks are the same in the finalized and non-finalized state, we
    // check the most efficient alternative first. (`chain` is always in memory,
    // but `db` stores blocks on disk, with a memory cache.)
    chain
        .as_ref()
        .and_then(|chain| chain.as_ref().transaction_hashes_for_block(hash_or_height))
        .or_else(|| db.transaction_hashes_for_block(hash_or_height))
}

/// Returns the [`transaction::Hash`]es for the block with `hash_or_height`,
/// if it exists in any chain in `chains` or finalized `db`.
/// The first chain in `chains` must be the best chain.
///
/// The returned hashes are in block order.
///
/// Returns `None` if the block is not found.
pub fn transaction_hashes_for_any_block<'a>(
    chains: impl Iterator<Item = &'a Arc<Chain>>,
    db: &ZebraDb,
    hash_or_height: HashOrHeight,
) -> Option<(Arc<[transaction::Hash]>, bool)> {
    // # Correctness
    //
    // Since blocks are the same in the finalized and non-finalized state, we
    // check the most efficient alternative first. (`chain` is always in memory,
    // but `db` stores blocks on disk, with a memory cache.)
    chains
        .enumerate()
        .find_map(|(i, chain)| {
            chain
                .as_ref()
                .transaction_hashes_for_block(hash_or_height)
                .map(|hashes| (hashes.clone(), i == 0))
        })
        .or_else(|| {
            db.transaction_hashes_for_block(hash_or_height)
                .map(|hashes| (hashes, true))
        })
}

/// Returns the [`Utxo`] for [`transparent::OutPoint`], if it exists in the
/// non-finalized `chain` or finalized `db`.
///
/// Non-finalized UTXOs are returned regardless of whether they have been spent.
///
/// Finalized UTXOs are only returned if they are unspent in the finalized chain.
/// They may have been spent in the non-finalized chain,
/// but this function returns them without checking for non-finalized spends,
/// because we don't know which non-finalized chain will be committed to the finalized state.
pub fn utxo<C>(chain: Option<C>, db: &ZebraDb, outpoint: transparent::OutPoint) -> Option<Utxo>
where
    C: AsRef<Chain>,
{
    // # Correctness
    //
    // Since UTXOs are the same in the finalized and non-finalized state,
    // we check the most efficient alternative first. (`chain` is always in
    // memory, but `db` stores transactions on disk, with a memory cache.)
    chain
        .and_then(|chain| chain.as_ref().created_utxo(&outpoint))
        .or_else(|| db.utxo(&outpoint).map(|utxo| utxo.utxo))
}

/// Returns the [`Utxo`] for [`transparent::OutPoint`], if it exists and is unspent in the
/// non-finalized `chain` or finalized `db`.
pub fn unspent_utxo<C>(
    chain: Option<C>,
    db: &ZebraDb,
    outpoint: transparent::OutPoint,
) -> Option<Utxo>
where
    C: AsRef<Chain>,
{
    match chain {
        Some(chain) if chain.as_ref().spent_utxos.contains_key(&outpoint) => None,
        chain => utxo(chain, db, outpoint),
    }
}

/// Returns the [`Hash`](transaction::Hash) of the transaction that spent an output at
/// the provided [`transparent::OutPoint`] or revealed the provided nullifier, if it exists
/// and is spent or revealed in the non-finalized `chain` or finalized `db` and its
/// spending transaction hash has been indexed.
#[cfg(feature = "indexer")]
pub fn spending_transaction_hash<C>(
    chain: Option<C>,
    db: &ZebraDb,
    spend: Spend,
) -> Option<transaction::Hash>
where
    C: AsRef<Chain>,
{
    chain
        .and_then(|chain| chain.as_ref().spending_transaction_hash(&spend))
        .or_else(|| db.spending_transaction_hash(&spend))
}

/// Returns the [`Utxo`] for [`transparent::OutPoint`], if it exists in any chain
/// in the `non_finalized_state`, or in the finalized `db`.
///
/// Non-finalized UTXOs are returned regardless of whether they have been spent.
///
/// Finalized UTXOs are only returned if they are unspent in the finalized chain.
/// They may have been spent in one or more non-finalized chains,
/// but this function returns them without checking for non-finalized spends,
/// because we don't know which non-finalized chain the request belongs to.
///
/// UTXO spends are checked once the block reaches the non-finalized state,
/// by [`check::utxo::transparent_spend()`](crate::service::check::utxo::transparent_spend).
pub fn any_utxo(
    non_finalized_state: NonFinalizedState,
    db: &ZebraDb,
    outpoint: transparent::OutPoint,
) -> Option<Utxo> {
    // # Correctness
    //
    // Since UTXOs are the same in the finalized and non-finalized state,
    // we check the most efficient alternative first. (`non_finalized_state` is always in
    // memory, but `db` stores transactions on disk, with a memory cache.)
    non_finalized_state
        .any_utxo(&outpoint)
        .or_else(|| db.utxo(&outpoint).map(|utxo| utxo.utxo))
}

/// Returns the [`BlockInfo`] with [`block::Hash`] or
/// [`Height`], if it exists in the non-finalized `chain` or finalized `db`.
pub fn block_info<C>(
    chain: Option<C>,
    db: &ZebraDb,
    hash_or_height: HashOrHeight,
) -> Option<BlockInfo>
where
    C: AsRef<Chain>,
{
    // # Correctness
    //
    // Since blocks are the same in the finalized and non-finalized state, we
    // check the most efficient alternative first. (`chain` is always in memory,
    // but `db` stores blocks on disk, with a memory cache.)
    chain
        .as_ref()
        .and_then(|chain| chain.as_ref().block_info(hash_or_height))
        .or_else(|| db.block_info(hash_or_height))
}
