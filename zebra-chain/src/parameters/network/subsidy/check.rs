//! Block subsidy, funding stream, and miner fee consensus checks.

#[cfg(test)]
mod tests;

use mset::MultiSet;
use zcash_primitives::transaction::zip248::{BundleType, CoinbaseBundle};

use crate::{
    amount::{
        Amount, DeferredPoolBalanceChange, Error as AmountError, NegativeAllowed, NonNegative,
    },
    block::{Block, Height},
    parameters::{Network, NetworkUpgrade},
    transaction::Transaction,
    transparent::{Address, Output},
};

use super::{
    founders_reward, founders_reward_address, funding_stream_address, funding_stream_values,
    nsm_fee_contribution, FundingStreamReceiver, ParameterSubsidy, SubsidyError,
};

/// An error from the block subsidy or miner fee checks on a block's coinbase transaction.
#[derive(thiserror::Error, Clone, Debug, PartialEq, Eq)]
#[allow(missing_docs)]
#[non_exhaustive]
pub enum CoinbaseTransactionError {
    #[error(transparent)]
    Subsidy(#[from] SubsidyError),

    #[error("founders reward address must be defined for height: {0:?}")]
    FoundersRewardAddressNotFound(Height),

    #[error("missing lockbox disbursements for NU6.1 activation block")]
    MissingLockboxDisbursements,

    #[error("An addressed funding stream must have a payout address")]
    FundingStreamAddressNotFound,

    #[error("invalid transparent value balance: {0}")]
    InvalidTransparentValueBalance(AmountError),
}

impl From<AmountError> for CoinbaseTransactionError {
    fn from(error: AmountError) -> Self {
        Self::Subsidy(error.into())
    }
}

/// Returns `Ok()` with the deferred pool balance change of the coinbase transaction if the block
/// subsidy in `block` is valid for `network`
///
/// For a V7 coinbase transaction, this also checks the block subsidy and the lockbox deposits
/// that its coinbase bundle states.
///
/// [3.9]: https://zips.z.cash/protocol/protocol.pdf#subsidyconcepts
pub fn subsidy_is_valid(
    block: &Block,
    net: &Network,
    expected_block_subsidy: Amount<NonNegative>,
) -> Result<DeferredPoolBalanceChange, CoinbaseTransactionError> {
    let height = block.coinbase_height().ok_or(SubsidyError::NoCoinbase)?;

    // A V7 coinbase transaction states the subsidy and the lockbox deposits. They are checked
    // first, because they must be right at every height, also where the subsidy is zero.
    if let Some(coinbase) = block
        .transactions
        .first()
        .and_then(|coinbase| coinbase.coinbase_bundle())
    {
        stated_subsidy_and_lockbox_deposits_are_valid(
            coinbase,
            height,
            net,
            expected_block_subsidy,
        )?;
    }

    // A zero subsidy removes proportional payouts, but not fixed lockbox disbursements.
    if expected_block_subsidy.is_zero()
        && Some(height) != NetworkUpgrade::Nu6_1.activation_height(net)
    {
        return Ok(DeferredPoolBalanceChange::zero());
    }

    let mut coinbase_outputs: MultiSet<Output> = block
        .transactions
        .first()
        .ok_or(SubsidyError::NoCoinbase)?
        .outputs()
        .iter()
        .cloned()
        .collect();

    let mut has_amount =
        |addr: &Address, amount| coinbase_outputs.remove(&Output::new(amount, addr.script()));

    // # Note
    //
    // Canopy activation is at the first halving on Mainnet, but not on Testnet. [ZIP-1014] only
    // applies to Mainnet; [ZIP-214] contains the specific rules for Testnet funding stream amount
    // values.
    //
    // [ZIP-1014]: <https://zips.z.cash/zip-1014>
    // [ZIP-214]: <https://zips.z.cash/zip-0214
    if NetworkUpgrade::current(net, height) < NetworkUpgrade::Canopy {
        // # Consensus
        //
        // > [Pre-Canopy] A coinbase transaction at `height ∈ {1 .. FoundersRewardLastBlockHeight}`
        // > MUST include at least one output that pays exactly `FoundersReward(height)` zatoshi
        // > with a standard P2SH script of the form `OP_HASH160 FounderRedeemScriptHash(height)
        // > OP_EQUAL` as its `scriptPubKey`.
        //
        // ## Notes
        //
        // - `FoundersRewardLastBlockHeight := max({height : N | Halving(height) < 1})`
        //
        // <https://zips.z.cash/protocol/protocol.pdf#foundersreward>

        if Height::MIN < height && height < net.height_for_first_halving() {
            let addr = founders_reward_address(net, height).ok_or(
                CoinbaseTransactionError::FoundersRewardAddressNotFound(height),
            )?;

            if !has_amount(&addr, founders_reward(net, height)) {
                Err(SubsidyError::FoundersRewardNotFound)?;
            }
        }

        Ok(DeferredPoolBalanceChange::zero())
    } else {
        // # Consensus
        //
        // > [Canopy onward] In each block with coinbase transaction `cb` at block height `height`,
        // > `cb` MUST contain at least the given number of distinct outputs for each of the
        // > following:
        //
        // > • for each funding stream `fs` active at that block height with a recipient identifier
        // > other than `DEFERRED_POOL` given by `fs.Recipient(height)`, one output that pays
        // > `fs.Value(height)` zatoshi in the prescribed way to the address represented by that
        // > recipient identifier;
        //
        // > • [NU6.1 onward] if the block height is `ZIP271ActivationHeight`,
        // > `ZIP271DisbursementChunks` equal outputs paying a total of `ZIP271DisbursementAmount`
        // > zatoshi in the prescribed way to the Key-Holder Organizations’ P2SH multisig address
        // > represented by `ZIP271DisbursementAddress`, as specified by [ZIP-271].
        //
        // > The term “prescribed way” is defined as follows:
        //
        // > The prescribed way to pay a transparent P2SH address is to use a standard P2SH script
        // > of the form `OP_HASH160 fs.RedeemScriptHash(height) OP_EQUAL` as the `scriptPubKey`.
        // > Here `fs.RedeemScriptHash(height)` is the standard redeem script hash for the recipient
        // > address for `fs.Recipient(height)` in _Base58Check_ form. Standard redeem script hashes
        // > are defined in [ZIP-48] for P2SH multisig addresses, or [Bitcoin-P2SH] for other P2SH
        // > addresses.
        //
        // <https://zips.z.cash/protocol/protocol.pdf#fundingstreams>
        //
        // ZIP 2008 assigns a P2PKH recipient. Match the standard script of the assigned address
        // exactly, retaining the prescribed P2SH scripts for all historical recipients.
        // <https://zips.z.cash/zip-2008>
        //
        // [ZIP-271]: <https://zips.z.cash/zip-0271>
        // [ZIP-48]: <https://zips.z.cash/zip-0048>
        // [Bitcoin-P2SH]: <https://developer.bitcoin.org/devguide/transactions.html#pay-to-script-hash-p2sh>

        let mut funding_streams = funding_stream_values(height, net, expected_block_subsidy)?;

        // The deferred pool contribution is checked in `miner_fees_are_valid()` according to
        // [ZIP-1015](https://zips.z.cash/zip-1015).
        let mut deferred_pool_balance_change = funding_streams
            .remove(&FundingStreamReceiver::Deferred)
            .unwrap_or_default()
            .constrain::<NegativeAllowed>()?;

        // Check the one-time lockbox disbursements in the NU6.1 activation block's coinbase tx
        // according to [ZIP-271] and [ZIP-1016].
        //
        // [ZIP-271]: <https://zips.z.cash/zip-0271>
        // [ZIP-1016]: <https://zips.z.cash/zip-101>
        if Some(height) == NetworkUpgrade::Nu6_1.activation_height(net) {
            let lockbox_disbursements = net.lockbox_disbursements(height);

            // The Mainnet and default Testnet disbursement lists are hardcoded and must be
            // non-empty. Custom testnets and Regtest may configure no disbursements, in which
            // case the NU6.1 activation block is not required to contain any disbursement
            // outputs.
            let must_have_disbursements =
                matches!(net, Network::Mainnet) || net.is_default_testnet();
            if lockbox_disbursements.is_empty() && must_have_disbursements {
                Err(CoinbaseTransactionError::MissingLockboxDisbursements)?;
            }

            deferred_pool_balance_change = lockbox_disbursements.into_iter().try_fold(
                deferred_pool_balance_change,
                |balance, (addr, expected_amount)| {
                    if !has_amount(&addr, expected_amount) {
                        Err(SubsidyError::OneTimeLockboxDisbursementNotFound)?;
                    }

                    balance
                        .checked_sub(expected_amount)
                        .ok_or(SubsidyError::Underflow)
                },
            )?;
        };

        // Only addressed streams create transparent outputs.
        for (receiver, expected_amount) in funding_streams {
            if receiver.requires_address() {
                let addr = funding_stream_address(height, net, receiver)
                    .ok_or(CoinbaseTransactionError::FundingStreamAddressNotFound)?;
                if !has_amount(addr, expected_amount) {
                    return Err(SubsidyError::FundingStreamNotFound.into());
                }
            }
        }

        Ok(DeferredPoolBalanceChange::new(deferred_pool_balance_change))
    }
}

/// Returns the identifier of the lockbox that `receiver` is, in the [ZIP 248] registry.
///
/// [ZIP 248]: https://zips.z.cash/zip-0248
pub fn lockbox_id(receiver: FundingStreamReceiver) -> Option<u64> {
    use FundingStreamReceiver::*;

    match receiver {
        Deferred => Some(0),
        FutureDevAndLegalDefenseFund => Some(1),
        Ecc | MajorGrants | ZcashFoundation => None,
    }
}

/// Returns the lockbox deposits that a V7 coinbase transaction ([ZIP 248]) must state at `height`,
/// as a lockbox identifier and a value, in ascending order of identifier.
///
/// [ZIP 248]: https://zips.z.cash/zip-0248#cross-bundle-and-chain-context-rules
pub fn v7_lockbox_deposits(
    height: Height,
    net: &Network,
    block_subsidy: Amount<NonNegative>,
) -> Result<Vec<(u64, Amount<NonNegative>)>, SubsidyError> {
    let mut deposits: Vec<_> = funding_stream_values(height, net, block_subsidy)?
        .into_iter()
        .filter_map(|(receiver, value)| Some((lockbox_id(receiver)?, value)))
        .filter(|(_lockbox_id, value)| !value.is_zero())
        .collect();
    deposits.sort_unstable_by_key(|(lockbox_id, _value)| *lockbox_id);

    Ok(deposits)
}

/// Returns `Ok(())` if `coinbase`, the coinbase bundle of a V7 coinbase transaction, states the
/// block subsidy and the lockbox deposits of the block at `height`.
///
/// # Consensus
///
/// > The `blockSubsidy` field of the coinbase bundle's effecting data MUST equal the block
/// > subsidy for that block
///
/// > In the `mLockboxDeposits` field of the coinbase bundle's effecting data:
/// >
/// > * every entry MUST have a `lockboxId` that is assigned in the Lockbox Identifier Registry;
/// > * every entry MUST have `value` equal to LockboxDeposit(lockboxId, height) for the height
/// >   of the block containing the transaction; and
/// > * for every assigned lockbox identifier id for which LockboxDeposit(id, height) is nonzero,
/// >   an entry with `lockboxId` equal to id MUST be present.
///
/// <https://zips.z.cash/zip-0248#cross-bundle-and-chain-context-rules>
///
/// `LockboxDeposit` is the total value of the funding streams to that lockbox. It is not reduced
/// by the lockbox disbursements of the block, so no V7 coinbase is valid in a block that has any.
/// A coinbase bundle has no zero deposit and no repeated lockbox, and lists its deposits in
/// ascending order of identifier, so only one list of deposits is valid at each height.
///
/// The other checks would not catch a wrong value here: `zcash_primitives` checks that the
/// outputs pay the stated subsidy less the stated deposits, and [`miner_fees_are_valid`] checks
/// that they pay the real subsidy less the real deposits. A subsidy and a deposit that are both
/// one zatoshi too high pass both.
fn stated_subsidy_and_lockbox_deposits_are_valid(
    coinbase: &CoinbaseBundle,
    height: Height,
    net: &Network,
    expected_block_subsidy: Amount<NonNegative>,
) -> Result<(), CoinbaseTransactionError> {
    if u64::from(coinbase.block_subsidy()) != u64::from(expected_block_subsidy) {
        Err(SubsidyError::CoinbaseSubsidyMismatch)?;
    }

    let expected_deposits = v7_lockbox_deposits(height, net, expected_block_subsidy)?
        .into_iter()
        .map(|(lockbox_id, value)| (lockbox_id, u64::from(value)));
    let stated_deposits = coinbase
        .lockbox_deposits()
        .iter()
        .map(|(lockbox_id, value)| (lockbox_id.to_u64(), u64::from(*value)));
    if !stated_deposits.eq(expected_deposits) {
        Err(SubsidyError::CoinbaseLockboxDepositsMismatch)?;
    }

    Ok(())
}

/// Returns `Ok(())` if the miner fees consensus rule is valid.
///
/// For a V7 coinbase transaction, this also checks the fees that it states.
///
/// `coinbase_tx` must already have passed transaction verification, which rejects a V7
/// transaction whose ZIP 233 value pool delta is positive. This check counts the ZIP 233 amount
/// toward the coinbase's total output without checking its sign.
///
/// [7.1.2]: https://zips.z.cash/protocol/protocol.pdf#txnconsensus
pub fn miner_fees_are_valid(
    coinbase_tx: &Transaction,
    height: Height,
    block_miner_fees: Amount<NonNegative>,
    expected_block_subsidy: Amount<NonNegative>,
    expected_deferred_pool_balance_change: DeferredPoolBalanceChange,
    network: &Network,
) -> Result<(), CoinbaseTransactionError> {
    // # Consensus
    //
    // > The fees collected by the coinbase transaction MUST equal the sum of the fees paid by
    // > all other transactions in the block, regardless of their transaction formats. [...] For
    // > a v7 coinbase transaction, its fee bundle value MUST equal this sum.
    //
    // <https://zips.z.cash/zip-0248#cross-bundle-and-chain-context-rules>
    //
    // A V7 coinbase transaction states the fees before the part that ZIP 235 removes from
    // circulation, and a missing fee entry states no fees. The balance check below would not
    // catch every wrong total: that part is rounded down, so totals of 4 and 5 zatoshis both
    // leave the miner 2.
    if coinbase_tx.coinbase_bundle().is_some() {
        let stated_fees = coinbase_tx
            .value_pool_deltas()
            .value_delta(BundleType::FEE)
            .map_or(0, i64::from);

        if stated_fees != block_miner_fees.zatoshis() {
            Err(SubsidyError::CoinbaseFeesMismatch)?;
        }
    }

    // A coinbase transaction may pay post-quantum (PQ) outputs from NU8. They are transparent
    // outputs, so they count towards the total output value like legacy outputs.
    let transparent_value_balance = coinbase_tx
        .outputs()
        .iter()
        .map(|output| output.value())
        .chain(coinbase_tx.pq_outputs().iter().map(|output| output.value()))
        .sum::<Result<Amount<NonNegative>, AmountError>>()
        .map_err(|_| SubsidyError::Overflow)?
        .constrain()
        .map_err(CoinbaseTransactionError::InvalidTransparentValueBalance)?;
    let sapling_value_balance = coinbase_tx.sapling_value_balance().sapling_amount();
    let orchard_value_balance = coinbase_tx.orchard_value_balance().orchard_amount();
    // [NU6.3 onward] The Ironwood pool is shielded too, so its value balance affects the coinbase
    // output value exactly like Sapling and Orchard. This is zero for pre-v6 coinbase transactions
    // (no Ironwood bundle), so it is a no-op before NU6.3.
    let ironwood_value_balance = coinbase_tx.ironwood_value_balance().ironwood_amount();

    // ZIP 1018 counts the scheduled FDLDF deposit as coinbase output at an active height.
    let fdldf = expected_fdldf_deposit(network, height, expected_block_subsidy)?;

    // # Consensus
    //
    // > - define the total output value of its coinbase transaction to be the total value in zatoshi of its transparent
    // >   outputs, minus vbalanceSapling, minus vbalanceOrchard, minus vbalanceIronwood, plus totalDeferredOutput(height),
    // >   plus zip233_amount;
    // > – define the total input value of its coinbase transaction to be the value in zatoshi of the block subsidy,
    // >   plus the transaction fees paid by transactions in the block.
    //
    // https://zips.z.cash/protocol/protocol.pdf#txnconsensus
    // https://zips.z.cash/zip-0233#changes-to-the-zcash-protocol-specification
    //
    // ZIP 233's amount is the negated NSM delta, zero before v7.
    let zip233_amount = -coinbase_tx.nsm_value_balance().nsm_amount();
    let total_output_value = (transparent_value_balance
        - sapling_value_balance
        - orchard_value_balance
        - ironwood_value_balance
        + expected_deferred_pool_balance_change.value()
        + fdldf.constrain::<NegativeAllowed>()?
        + zip233_amount)
        .map_err(|_| SubsidyError::Overflow)?;

    // # Consensus
    //
    // > For every block from NU7 activation onward, the coinbase transaction MUST be balanced using
    // > MinerFees in place of TransactionFees
    //
    // where `MinerFees(height) := TransactionFees(height) - NSMFeeContribution(height)`.
    //
    // https://github.com/zcash/zips/pull/1363
    let claimable_miner_fees = (block_miner_fees
        - nsm_fee_contribution(height, network, block_miner_fees))
    .map_err(|_| SubsidyError::Overflow)?;

    let total_input_value =
        (expected_block_subsidy + claimable_miner_fees).map_err(|_| SubsidyError::Overflow)?;

    // # Consensus
    //
    // > [Pre-NU6] The total output of a coinbase transaction MUST NOT be greater than its total
    // input.
    //
    // > [NU6 onward] The total output of a coinbase transaction MUST be equal to its total input.
    if if NetworkUpgrade::current(network, height) < NetworkUpgrade::Nu6 {
        total_output_value > total_input_value
    } else {
        total_output_value != total_input_value
    } {
        Err(SubsidyError::InvalidMinerFees)?
    };

    Ok(())
}

/// Returns the scheduled FDLDF share of the block subsidy at this height.
fn expected_fdldf_deposit(
    network: &Network,
    height: Height,
    expected_block_subsidy: Amount<NonNegative>,
) -> Result<Amount<NonNegative>, AmountError> {
    // Funding streams take effect from Canopy, including on configurable networks.
    if NetworkUpgrade::current(network, height) < NetworkUpgrade::Canopy {
        return Ok(Amount::zero());
    }

    network
        .funding_streams(height)
        .and_then(|streams| streams.recipient(FundingStreamReceiver::FutureDevAndLegalDefenseFund))
        .map_or(Ok(Amount::zero()), |recipient| {
            recipient.value(expected_block_subsidy)
        })
}
