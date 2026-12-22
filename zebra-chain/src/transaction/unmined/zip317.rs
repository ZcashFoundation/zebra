//! An implementation of the [ZIP-317] fee calculations for [UnminedTx]s:
//! - [conventional fee](https://zips.z.cash/zip-0317#fee-calculation)
//! - [block production transaction weight](https://zips.z.cash/zip-0317#block-production)

use std::cmp::max;

use thiserror::Error;

use crate::{
    amount::{Amount, NonNegative},
    block::MAX_BLOCK_BYTES,
    parameters::NetworkUpgrade,
    serialization::{CompactSize64, ZcashSerialize},
    transaction::{Transaction, TxVersion, UnminedTx},
    transparent,
};

#[cfg(test)]
mod tests;

/// The marginal fee for the ZIP-317 fee calculation, in zatoshis per logical action.
//
// TODO: allow Amount<NonNegative> in constants
pub const MARGINAL_FEE: u64 = 400;

/// The number of grace logical actions allowed by the ZIP-317 fee calculation.
const GRACE_ACTIONS: u32 = 2;

/// The standard size of P2PKH inputs for the ZIP-317 fee calculation before Revision 3 (NU8),
/// in bytes.
const P2PKH_STANDARD_INPUT_SIZE: usize = 150;

/// The standard size of P2PKH inputs for the ZIP-317 fee calculation from Revision 3 (NU8),
/// in bytes.
const NU8_P2PKH_STANDARD_INPUT_SIZE: usize = 160;

/// The number of post-quantum (PQ) input bytes that count as much as one legacy transparent
/// input byte in the ZIP-317 fee calculation from Revision 3 (NU8): a logical action is 160
/// legacy input bytes or 800 PQ input bytes ([ZIP-273]).
///
/// [ZIP-273]: https://zips.z.cash/zip-0273#fees
const NU8_LEGACY_INPUT_BYTE_WEIGHT: usize = 5;

/// The standard size of p2pkh outputs for the ZIP-317 fee calculation, in bytes.
const P2PKH_STANDARD_OUTPUT_SIZE: usize = 34;

/// The wire size of the `TransparentSighashInfo` field in each V7 `TransparentInputAuth` entry
/// for sighash variant 0 (`compactSize(1) || [0x00]`), in bytes.
const V7_SIGHASH_INFO_SIZE: usize = 2;

/// The size of a post-quantum (PQ) input without its length-prefixed input script, for the
/// ZIP-317 fee calculation, in bytes: a 36-byte outpoint, a 4-byte sequence number, and the
/// 2-byte `TransparentSighashInfo` of its V7 authorization.
const PQ_INPUT_SIZE_WITHOUT_SCRIPT: usize = 36 + 4 + V7_SIGHASH_INFO_SIZE;

/// The weight ratio cap for ZIP-317 block production.
/// `weight_ratio_cap` in ZIP-317.
const BLOCK_PRODUCTION_WEIGHT_RATIO_CAP: f32 = 10.0;

/// The minimum fee for the block production weight ratio calculation, in zatoshis.
/// If a transaction has a lower fee, this value is used instead.
///
/// This avoids special handling for transactions with zero weight.
const MIN_BLOCK_PRODUCTION_SUBSTITUTE_FEE: i64 = 1;

/// If a tx has more than `BLOCK_UNPAID_ACTION_LIMIT` "unpaid actions", it will never be mined by
/// the [_Recommended algorithm for block template construction_][alg-def], implemented in Zebra
/// [here][alg-impl].
///
/// [alg-def]: https://zips.z.cash/zip-0317#recommended-algorithm-for-block-template-construction
/// [alg-impl]: https://github.com/zcashfoundation/zebra/blob/95e4d0973caac075b47589f6a05f9d744acd3db3/zebra-rpc/src/methods/get_block_template_rpcs/zip317.rs#L39
pub const BLOCK_UNPAID_ACTION_LIMIT: u32 = 0;

/// The minimum fee per kilobyte for Zebra mempool transactions.
/// Also used as the minimum fee for a mempool transaction.
///
/// Based on `DEFAULT_MIN_RELAY_TX_FEE` in `zcashd`:
/// <https://github.com/zcash/zcash/blob/f512291ff20098291442e83713de89bcddc07546/src/main.h#L71-L72>
///
/// This is a `usize` to simplify transaction size-based calculation code.
pub const MIN_MEMPOOL_TX_FEE_RATE: usize = 100;

/// The fee cap for [`MIN_MEMPOOL_TX_FEE_RATE`] minimum required mempool fees.
///
/// Based on `LEGACY_DEFAULT_FEE` in `zcashd`:
/// <https://github.com/zcash/zcash/blob/9e856cfc5b81aa2607a16a23ff5584ea10014de6/src/amount.h#L35-L36>
///
/// Lowered to the minimum conventional fee, two grace actions at [`MARGINAL_FEE`], so that this
/// size-based minimum never rejects a transaction that pays its conventional fee.
///
/// This is a `usize` to simplify transaction size-based calculation code.
pub const MEMPOOL_TX_FEE_REQUIREMENT_CAP: usize = 800;

/// Returns the conventional fee for `transaction`, as defined by [ZIP-317], with the post-quantum
/// (PQ) input sizing and the PQ consolidation discount of [`conventional_actions`].
///
/// [ZIP-317]: https://zips.z.cash/zip-0317#fee-calculation
pub fn conventional_fee(transaction: &Transaction) -> Amount<NonNegative> {
    // zcash_primitives checks for non-p2pkh inputs, but Zebra doesn't.
    // Conventional fees are only used in the standard rules for mempool eviction
    // and block production, so these implementations are compatible.
    //
    // <https://github.com/zcash/librustzcash/blob/main/zcash_primitives/src/transaction/fees/zip317.rs#L135>

    let marginal_fee: Amount<NonNegative> = MARGINAL_FEE.try_into().expect("fits in amount");

    // marginal_fee * max(logical_actions, GRACE_ACTIONS)
    let conventional_fee = marginal_fee * conventional_actions(transaction).into();

    conventional_fee.expect("conventional fee is positive and limited by serialized size limit")
}

/// Returns the number of unpaid actions for `transaction`, as defined by [ZIP-317].
///
/// [ZIP-317]: https://zips.z.cash/zip-0317#block-production
pub fn unpaid_actions(transaction: &UnminedTx, miner_fee: Amount<NonNegative>) -> u32 {
    // max(logical_actions, GRACE_ACTIONS)
    let conventional_actions = conventional_actions(&transaction.transaction);

    // floor(tx.fee / marginal_fee)
    let marginal_fee_weight_ratio = miner_fee / MARGINAL_FEE;
    let marginal_fee_weight_ratio: i64 = marginal_fee_weight_ratio
        .expect("marginal fee is not zero")
        .into();

    // max(0, conventional_actions - marginal_fee_weight_ratio)
    //
    // Subtracting MAX_MONEY/400 from a u32 can't go above i64::MAX.
    let unpaid_actions = i64::from(conventional_actions) - marginal_fee_weight_ratio;

    unpaid_actions.try_into().unwrap_or_default()
}

/// Returns the block production fee weight ratio for `transaction`, as defined by [ZIP-317].
///
/// This calculation will always return a positive, non-zero value.
///
/// [ZIP-317]: https://zips.z.cash/zip-0317#block-production
pub fn conventional_fee_weight_ratio(
    transaction: &UnminedTx,
    miner_fee: Amount<NonNegative>,
) -> f32 {
    // Check that this function will always return a positive, non-zero value.
    //
    // The maximum number of logical actions in a block is actually
    // MAX_BLOCK_BYTES / MIN_ACTION_BYTES. MIN_ACTION_BYTES is currently
    // the minimum transparent output size, but future transaction versions could change this.
    assert!(
        MIN_BLOCK_PRODUCTION_SUBSTITUTE_FEE as f32 / MAX_BLOCK_BYTES as f32 > 0.0,
        "invalid block production constants: the minimum fee ratio must not be zero"
    );

    let miner_fee = max(miner_fee.into(), MIN_BLOCK_PRODUCTION_SUBSTITUTE_FEE) as f32;

    let conventional_fee = i64::from(transaction.conventional_fee) as f32;

    let uncapped_weight = miner_fee / conventional_fee;

    uncapped_weight.min(BLOCK_PRODUCTION_WEIGHT_RATIO_CAP)
}

/// Returns the post-quantum (PQ) input bytes that count towards the conventional fee, after a
/// consolidation discount of up to half of `pq_input_bytes`.
///
/// This discount is not part of [ZIP-317] or [ZIP-273]: ZIP 273 counts every PQ input byte at 800
/// bytes per action, with no discount for consolidation. It is ported from Zakura's fee policy
/// ([Zakura #3068]), which doesn't follow those ZIPs here. Zebra needs the same rule so that both
/// nodes agree on which transactions pay the conventional fee, and relay and mine the same
/// transactions.
///
/// A transaction that spends at least two PQ inputs and creates fewer transparent outputs
/// shrinks the transparent UTXO set. Each removed output earns a credit of `1 / (2 * inputs)`
/// of the PQ input bytes, so removing every output halves them, and each new legacy or PQ
/// transparent output offsets one removal. Legacy inputs earn no credit.
///
/// The credit is based on the average PQ input size, not on the sizes of the inputs that are
/// removed, so adding small PQ inputs to a spend that gets no discount can earn one. Zakura
/// computes it the same way.
///
/// [ZIP-273]: https://zips.z.cash/zip-0273#fees
/// [ZIP-317]: https://zips.z.cash/zip-0317#fee-calculation
/// [Zakura #3068]: https://github.com/zakura-core/zakura/pull/3068
fn pq_input_bytes_after_consolidation_discount(
    pq_input_bytes: usize,
    pq_inputs: usize,
    transparent_outputs: usize,
) -> usize {
    if pq_inputs < 2 || pq_inputs <= transparent_outputs {
        return pq_input_bytes;
    }

    // Widen before multiplying so the product also fits on 32-bit targets. A transaction is at
    // most 2 MB, so its byte and item counts fit in u128. The credit is rounded down.
    let credit = (pq_input_bytes as u128 * (pq_inputs - transparent_outputs) as u128)
        / (2 * pq_inputs as u128);

    pq_input_bytes
        - usize::try_from(credit).expect("the credit is at most half of the PQ input bytes")
}

/// Returns the conventional actions for `transaction`, `max(logical_actions, GRACE_ACTIONS)`,
/// as defined by [ZIP-317], with the post-quantum (PQ) input sizing of [ZIP-273].
///
/// Unlike those ZIPs, PQ inputs that consolidate transparent outputs get a discount of up to half
/// of their bytes. This rule is ported from Zakura, which doesn't follow the ZIPs here, to keep
/// both nodes counting the same conventional actions.
///
/// [ZIP-273]: https://zips.z.cash/zip-0273#fees
/// [ZIP-317]: https://zips.z.cash/zip-0317#fee-calculation
pub fn conventional_actions(transaction: &Transaction) -> u32 {
    // For V7 transactions (ZIP 248), each legacy transparent input contributes the size of its
    // `TransparentInputEffecting` plus its `TransparentInputAuth`, which includes the 2-byte
    // `TransparentSighashInfo` field alongside the length-prefixed `scriptSig`.
    let v7_legacy_sighash_info_size = if transaction.tx_version() == TxVersion::V7 {
        V7_SIGHASH_INFO_SIZE
    } else {
        0
    };

    let legacy_in_total_size: usize = transaction
        .inputs()
        .iter()
        .map(|input| input.zcash_serialized_size() + v7_legacy_sighash_info_size)
        .sum();

    // Post-quantum (PQ) inputs and outputs count as transparent inputs and outputs, at their
    // encoded sizes.
    let pq_in_total_size: usize = transaction
        .pq_unlock_scripts()
        .map(|script| {
            let script_len = u64::try_from(script.len()).expect("script lengths fit in u64");
            PQ_INPUT_SIZE_WITHOUT_SCRIPT
                + CompactSize64::from(script_len).zcash_serialized_size()
                + script.len()
        })
        .sum();

    let pq_output_size =
        usize::try_from(transparent::PqOutput::SERIALIZED_SIZE).expect("42 bytes fit in usize");
    let pq_output_count = transaction.pq_output_count();
    let outputs = transaction.outputs();
    let tx_out_total_size: usize = outputs
        .iter()
        .map(|output| output.zcash_serialized_size())
        .sum::<usize>()
        + pq_output_count * pq_output_size;

    // Spending many PQ inputs into fewer transparent outputs, such as shielding a batch of mining
    // rewards, is discounted. The serialized size used by the other mempool checks is unchanged.
    let pq_in_total_size = pq_input_bytes_after_consolidation_discount(
        pq_in_total_size,
        transaction.pq_unlock_scripts().count(),
        outputs.len() + pq_output_count,
    );

    let n_join_split = transaction.joinsplit_count();
    let n_spends_sapling = transaction.sapling_spends_count();
    let n_outputs_sapling = transaction.sapling_outputs().count();
    let n_actions_orchard = transaction.orchard_actions().count();
    // Ironwood actions have the same structure and cost as Orchard actions, so they are counted
    // the same way. This is zero for pre-v6 transactions.
    let n_actions_ironwood = transaction.ironwood_actions().count();

    // ZIP 317 Revision 3 raises `p2pkh_standard_input_size` from 150 to 160 bytes from NU8
    // activation for transactions of every version. From NU7 onward, every valid transaction is
    // V5 or later and embeds the consensus branch ID of its target block's network upgrade.
    let is_revision_3 = transaction.tx_version() == TxVersion::V7
        || transaction
            .network_upgrade()
            .is_some_and(|nu| nu >= NetworkUpgrade::Nu8);

    let tx_in_logical_actions = if is_revision_3 {
        // Revision 3 combines the legacy input bytes `T` and the PQ input bytes `P` before it
        // rounds, as `ceiling((5 * T + P) / 800)` ([ZIP-273]). Without PQ inputs, that is
        // `ceiling(T / 160)`. A transaction is at most 2 MB, so the weighted size can't overflow.
        //
        // `P` is after the consolidation discount ported from Zakura, which ZIP 273 doesn't have.
        (NU8_LEGACY_INPUT_BYTE_WEIGHT * legacy_in_total_size + pq_in_total_size)
            .div_ceil(NU8_LEGACY_INPUT_BYTE_WEIGHT * NU8_P2PKH_STANDARD_INPUT_SIZE)
    } else {
        // Only V7 transactions have PQ inputs.
        legacy_in_total_size.div_ceil(P2PKH_STANDARD_INPUT_SIZE)
    };
    let tx_out_logical_actions = tx_out_total_size.div_ceil(P2PKH_STANDARD_OUTPUT_SIZE);

    let logical_actions = max(tx_in_logical_actions, tx_out_logical_actions)
        + 2 * n_join_split
        + max(n_spends_sapling, n_outputs_sapling)
        + n_actions_orchard
        + n_actions_ironwood;
    let logical_actions: u32 = logical_actions
        .try_into()
        .expect("transaction items are limited by serialized size limit");

    max(GRACE_ACTIONS, logical_actions)
}

/// Make ZIP-317 checks before inserting a transaction into the mempool.
pub fn mempool_checks(
    unpaid_actions: u32,
    miner_fee: Amount<NonNegative>,
    transaction_size: usize,
) -> Result<(), Error> {
    // # Standard Rule
    //
    // > If a transaction has more than `block_unpaid_action_limit` "unpaid actions" as defined by the
    // > Recommended algorithm for block template construction, it will never be mined by that algorithm.
    // > Nodes MAY drop these transactions.
    //
    // <https://zips.z.cash/zip-0317#transaction-relaying>
    if unpaid_actions > BLOCK_UNPAID_ACTION_LIMIT {
        return Err(Error::UnpaidActions);
    }

    // # Standard Rule
    //
    // > Nodes that normally relay transactions are expected to do so for transactions that pay at least the
    // > conventional fee as specified in this ZIP.
    //
    // <https://zips.z.cash/zip-0317#transaction-relaying>
    //
    // In Zebra, we use a similar minimum fee rate to `zcashd` v5.5.0 and later.
    // Transactions must pay a fee of at least 100 zatoshis per 1000 bytes of serialized size,
    // with a maximum fee of 800 zatoshis.
    //
    // <https://github.com/zcash/zcash/blob/9e856cfc5b81aa2607a16a23ff5584ea10014de6/src/amount.cpp#L24-L37>
    //
    // In zcashd this is `DEFAULT_MIN_RELAY_TX_FEE` and `LEGACY_DEFAULT_FEE`:
    // <https://github.com/zcash/zcash/blob/f512291ff20098291442e83713de89bcddc07546/src/main.h#L71-L72>
    // <https://github.com/zcash/zcash/blob/9e856cfc5b81aa2607a16a23ff5584ea10014de6/src/amount.h#L35-L36>
    //
    // ## Note
    //
    // If the check above for the maximum number of unpaid actions passes with
    // [`BLOCK_UNPAID_ACTION_LIMIT`] set to zero, then there is no way for the legacy check below to
    // fail. This renders the legacy check redundant in that case.

    const KILOBYTE: usize = 1000;

    let max_block_size = usize::try_from(MAX_BLOCK_BYTES).map_err(|_| Error::InvalidMinFee)?;

    // Blocks, and therefore, txs are limited to 2 MB and usize is at least 4 GB, implying that we
    // can multiply MIN_MEMPOOL_TX_FEE_RATE by transaction_size without overflow.
    assert!(MIN_MEMPOOL_TX_FEE_RATE < usize::MAX / max_block_size);

    let min_fee: u64 = (MIN_MEMPOOL_TX_FEE_RATE * transaction_size / KILOBYTE)
        .clamp(MIN_MEMPOOL_TX_FEE_RATE, MEMPOOL_TX_FEE_REQUIREMENT_CAP)
        .try_into()
        .map_err(|_| Error::InvalidMinFee)?;

    let min_fee = Amount::<NonNegative>::try_from(min_fee).map_err(|_| Error::InvalidMinFee)?;

    if miner_fee < min_fee {
        return Err(Error::FeeBelowMinimumRate);
    }

    Ok(())
}

/// Errors related to ZIP-317.
#[derive(Error, Clone, Debug, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Error {
    #[error("Unpaid actions is higher than the limit")]
    UnpaidActions,

    #[error("Transaction fee is below the minimum fee rate")]
    FeeBelowMinimumRate,

    #[error("Minimum fee could not be calculated")]
    InvalidMinFee,
}
