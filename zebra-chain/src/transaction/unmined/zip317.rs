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
const P2PKH_STANDARD_INPUT_SIZE: u64 = 150;

/// The standard size of P2PKH inputs for the ZIP-317 fee calculation from Revision 3 (NU8),
/// in bytes.
const NU8_P2PKH_STANDARD_INPUT_SIZE: u64 = 160;

/// The post-quantum (PQ) input byte allowance per logical action for the ZIP-317 fee calculation
/// from Revision 3 (NU8), in bytes ([ZIP-273], [ZIP-317]).
///
/// [ZIP-273]: https://zips.z.cash/zip-0273#fees
/// [ZIP-317]: https://zips.z.cash/zip-0317#fee-calculation
const PQ_STANDARD_INPUT_SIZE: u64 = 800;

/// The per-byte weight of legacy transparent input bytes relative to PQ input bytes in the V7
/// transparent input action term `ceiling((5 * T + P) / 800)` (`800 / 160 = 5`).
const V7_LEGACY_INPUT_WEIGHT: u64 = PQ_STANDARD_INPUT_SIZE / NU8_P2PKH_STANDARD_INPUT_SIZE;

/// The standard size of p2pkh outputs for the ZIP-317 fee calculation, in bytes.
const P2PKH_STANDARD_OUTPUT_SIZE: usize = 34;

/// The wire size of the `TransparentSighashInfo` field in each V7 `TransparentInputAuth` entry
/// for sighash variant 0 (`compactSize(1) || [0x00]`), in bytes.
const V7_SIGHASH_INFO_SIZE: u64 = 2;

/// The size of a post-quantum (PQ) input without its length-prefixed input script, for the
/// ZIP-317 fee calculation, in bytes: a 36-byte outpoint, a 4-byte sequence number, and the
/// 2-byte `TransparentSighashInfo` of its V7 authorization.
const PQ_INPUT_SIZE_WITHOUT_SCRIPT: u64 = 36 + 4 + V7_SIGHASH_INFO_SIZE;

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

/// Returns the conventional fee for `transaction`, as defined by [ZIP-317].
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

/// Returns the total serialized byte count of legacy transparent inputs in `transaction`, adding
/// `extra_per_input` bytes per input (`V7_SIGHASH_INFO_SIZE` for V7, `0` for pre-V7).
fn legacy_input_total_size(transaction: &Transaction, extra_per_input: u64) -> u64 {
    transaction.inputs().iter().fold(0_u64, |total, input| {
        let input_size = u64::try_from(input.zcash_serialized_size())
            .expect("Zebra targets 32-bit and 64-bit platforms where usize fits in u64");
        let weighted_input_size = input_size
            .checked_add(extra_per_input)
            .expect("input size is bounded by in-memory slice length (< isize::MAX)");
        total
            .checked_add(weighted_input_size)
            .expect("sum of in-memory legacy input sizes cannot exceed u64::MAX")
    })
}

/// Returns the total encoded byte count of post-quantum transparent inputs in `transaction`.
fn pq_input_total_size(transaction: &Transaction) -> u64 {
    transaction
        .pq_unlock_scripts()
        .fold(0_u64, |total, script| {
            let script_len = u64::try_from(script.len())
                .expect("Zebra targets 32-bit and 64-bit platforms where usize fits in u64");
            let prefix_len = u64::try_from(CompactSize64::from(script_len).zcash_serialized_size())
                .expect("CompactSize encodings are at most 9 bytes, which fits in u64");
            let pq_input_size = PQ_INPUT_SIZE_WITHOUT_SCRIPT
                .checked_add(prefix_len)
                .and_then(|n| n.checked_add(script_len))
                .expect("42-byte header plus <=9-byte prefix plus slice length fits in u64");
            total
                .checked_add(pq_input_size)
                .expect("sum of in-memory PQ input sizes cannot exceed u64::MAX")
        })
}

/// Returns the transparent input logical action term for `transaction` under [ZIP-317] and
/// [ZIP-273].
///
/// [ZIP-273]: https://zips.z.cash/zip-0273#fees
/// [ZIP-317]: https://zips.z.cash/zip-0317#fee-calculation
fn transparent_input_logical_actions(transaction: &Transaction) -> u64 {
    const _: () =
        assert!(PQ_STANDARD_INPUT_SIZE == V7_LEGACY_INPUT_WEIGHT * NU8_P2PKH_STANDARD_INPUT_SIZE);

    if transaction.tx_version() != TxVersion::V7 {
        debug_assert_eq!(
            transaction.pq_unlock_scripts().count(),
            0,
            "pre-V7 transactions have no post-quantum inputs"
        );

        // ZIP 317 Revision 3 raises `p2pkh_standard_input_size` from 150 to 160 bytes from NU8
        // activation for transactions of every version. From NU7 onward, every valid transaction
        // is V5 or later and embeds the consensus branch ID of its target block's network upgrade.
        let p2pkh_standard_input_size = if transaction
            .network_upgrade()
            .is_some_and(|nu| nu >= NetworkUpgrade::Nu8)
        {
            NU8_P2PKH_STANDARD_INPUT_SIZE
        } else {
            P2PKH_STANDARD_INPUT_SIZE
        };

        return legacy_input_total_size(transaction, 0).div_ceil(p2pkh_standard_input_size);
    }

    // For V7 transactions (ZIP 248, ZIP 273, ZIP 317 Revision 3), legacy input bytes `T` (including
    // each input's 2-byte `TransparentSighashInfo`) and PQ input bytes `P` (1 action per 800 bytes)
    // are combined before rounding as `ceiling((5 * T + P) / 800)`.
    let legacy_in_total_size = legacy_input_total_size(transaction, V7_SIGHASH_INFO_SIZE);
    let pq_in_total_size = pq_input_total_size(transaction);
    let weighted_in_size = legacy_in_total_size
        .checked_mul(V7_LEGACY_INPUT_WEIGHT)
        .and_then(|weighted_legacy| weighted_legacy.checked_add(pq_in_total_size))
        .expect("each Input occupies >=64 bytes in memory, so 5 * T + P cannot exceed u64::MAX");

    weighted_in_size.div_ceil(PQ_STANDARD_INPUT_SIZE)
}

/// Returns the transparent output logical action term for `transaction` under [ZIP-317] and
/// [ZIP-273], counting 42 bytes per PQ output against `P2PKH_STANDARD_OUTPUT_SIZE` (34 bytes).
///
/// [ZIP-273]: https://zips.z.cash/zip-0273#fees
/// [ZIP-317]: https://zips.z.cash/zip-0317#fee-calculation
fn transparent_output_logical_actions(transaction: &Transaction) -> u64 {
    let pq_output_count = u64::try_from(transaction.pq_output_count())
        .expect("Zebra targets 32-bit and 64-bit platforms where usize fits in u64");
    let pq_out_total_size = pq_output_count
        .checked_mul(u64::from(transparent::PqOutput::SERIALIZED_SIZE))
        .expect("each PqOutput occupies >=40 bytes in memory, so count * 42 fits in u64");
    let legacy_out_total_size = transaction.outputs().iter().fold(0_u64, |total, output| {
        let output_size = u64::try_from(output.zcash_serialized_size())
            .expect("Zebra targets 32-bit and 64-bit platforms where usize fits in u64");
        total
            .checked_add(output_size)
            .expect("sum of in-memory legacy output sizes cannot exceed u64::MAX")
    });
    let tx_out_total_size = legacy_out_total_size
        .checked_add(pq_out_total_size)
        .expect("combined in-memory legacy and PQ output sizes cannot exceed u64::MAX");
    let p2pkh_standard_output_size = u64::try_from(P2PKH_STANDARD_OUTPUT_SIZE)
        .expect("P2PKH_STANDARD_OUTPUT_SIZE is 34, which fits in u64");

    tx_out_total_size.div_ceil(p2pkh_standard_output_size)
}

/// Returns the conventional actions for `transaction`, `max(logical_actions, GRACE_ACTIONS)`,
/// as defined by [ZIP-317] and [ZIP-273].
///
/// For V7 transactions ([ZIP-248], [ZIP-273]), the transparent input action count is
/// `ceiling((5 * T + P) / 800)`, combining total legacy transparent input bytes `T` (each input's
/// serialized size plus its 2-byte `TransparentSighashInfo`, weighted at 160 bytes per action) and
/// total encoded post-quantum input bytes `P` (800 bytes per action) before rounding.
///
/// [ZIP-248]: https://zips.z.cash/zip-0248
/// [ZIP-273]: https://zips.z.cash/zip-0273#fees
/// [ZIP-317]: https://zips.z.cash/zip-0317#fee-calculation
pub fn conventional_actions(transaction: &Transaction) -> u32 {
    let tx_in_logical_actions = transparent_input_logical_actions(transaction);
    let tx_out_logical_actions = transparent_output_logical_actions(transaction);

    let n_join_split = u64::try_from(transaction.joinsplit_count())
        .expect("Zebra targets 32-bit and 64-bit platforms where usize fits in u64");
    let n_spends_sapling = u64::try_from(transaction.sapling_spends_count())
        .expect("Zebra targets 32-bit and 64-bit platforms where usize fits in u64");
    let n_outputs_sapling = u64::try_from(transaction.sapling_outputs().count())
        .expect("Zebra targets 32-bit and 64-bit platforms where usize fits in u64");
    let n_actions_orchard = u64::try_from(transaction.orchard_actions().count())
        .expect("Zebra targets 32-bit and 64-bit platforms where usize fits in u64");
    // Ironwood actions have the same structure and cost as Orchard actions, so they are counted
    // the same way. This is zero for pre-v6 transactions.
    let n_actions_ironwood = u64::try_from(transaction.ironwood_actions().count())
        .expect("Zebra targets 32-bit and 64-bit platforms where usize fits in u64");

    let join_split_actions = n_join_split
        .checked_mul(2)
        .expect("JoinSplit slice length is < isize::MAX, so twice the count fits in u64");
    let logical_actions = max(tx_in_logical_actions, tx_out_logical_actions)
        .checked_add(join_split_actions)
        .and_then(|n| n.checked_add(max(n_spends_sapling, n_outputs_sapling)))
        .and_then(|n| n.checked_add(n_actions_orchard))
        .and_then(|n| n.checked_add(n_actions_ironwood))
        .expect("in-memory transaction component counts are bounded below isize::MAX");
    let logical_actions = u32::try_from(logical_actions)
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
