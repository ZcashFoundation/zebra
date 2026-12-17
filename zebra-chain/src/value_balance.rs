//! Balances in chain value pools and transaction value pools.

use crate::{
    amount::{self, Amount, Constraint, NegativeAllowed, NonNegative},
    parameters::subsidy::SubsidyError,
};

use core::fmt;

#[cfg(any(test, feature = "proptest-impl"))]
use std::{borrow::Borrow, collections::HashMap};

#[cfg(any(test, feature = "proptest-impl"))]
use crate::{amount::MAX_MONEY, transaction::Transaction, transparent};

#[cfg(any(test, feature = "proptest-impl"))]
mod arbitrary;

#[cfg(test)]
mod tests;

use ValueBalanceError::*;

/// The number of bytes in a serialized [`ValueBalance`]: eight bytes per chain value pool.
///
/// Legacy records without trailing pools stay parsable, see [`ValueBalance::from_bytes`].
pub const SERIALIZED_SIZE: usize = 64;

/// A balance in each chain value pool or transaction value pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct ValueBalance<C> {
    transparent: Amount<C>,
    sprout: Amount<C>,
    sapling: Amount<C>,
    orchard: Amount<C>,
    deferred: Amount<C>,
    ironwood: Amount<C>,

    /// The NSM value balance, `NSMValueBalance`: value removed from circulation and not yet
    /// reissued through block subsidies.
    ///
    /// It is not in circulation and is excluded from the issued supply (see [`Self::total`]).
    nsm: Amount<C>,

    /// Future Dev and Legal Defense Fund Lockbox balance.
    fdldf: Amount<C>,
}

impl<C> ValueBalance<C>
where
    C: Constraint + Copy,
{
    /// Creates a [`ValueBalance`] from the given transparent amount.
    pub fn from_transparent_amount(transparent_amount: Amount<C>) -> Self {
        ValueBalance {
            transparent: transparent_amount,
            ..ValueBalance::zero()
        }
    }

    /// Creates a [`ValueBalance`] from the given sprout amount.
    pub fn from_sprout_amount(sprout_amount: Amount<C>) -> Self {
        ValueBalance {
            sprout: sprout_amount,
            ..ValueBalance::zero()
        }
    }

    /// Creates a [`ValueBalance`] from the given sapling amount.
    pub fn from_sapling_amount(sapling_amount: Amount<C>) -> Self {
        ValueBalance {
            sapling: sapling_amount,
            ..ValueBalance::zero()
        }
    }

    /// Creates a [`ValueBalance`] from the given orchard amount.
    pub fn from_orchard_amount(orchard_amount: Amount<C>) -> Self {
        ValueBalance {
            orchard: orchard_amount,
            ..ValueBalance::zero()
        }
    }

    /// Creates a [`ValueBalance`] from the given ironwood amount.
    pub fn from_ironwood_amount(ironwood_amount: Amount<C>) -> Self {
        ValueBalance {
            ironwood: ironwood_amount,
            ..ValueBalance::zero()
        }
    }

    /// Creates a [`ValueBalance`] from the given NSM amount.
    pub fn from_nsm_amount(nsm_amount: Amount<C>) -> Self {
        ValueBalance {
            nsm: nsm_amount,
            ..ValueBalance::zero()
        }
    }

    /// Get the transparent amount from the [`ValueBalance`].
    pub fn transparent_amount(&self) -> Amount<C> {
        self.transparent
    }

    /// Insert a transparent value balance into a given [`ValueBalance`]
    /// leaving the other values untouched.
    pub fn set_transparent_value_balance(
        &mut self,
        transparent_value_balance: ValueBalance<C>,
    ) -> &Self {
        self.transparent = transparent_value_balance.transparent;
        self
    }

    /// Get the sprout amount from the [`ValueBalance`].
    pub fn sprout_amount(&self) -> Amount<C> {
        self.sprout
    }

    /// Insert a sprout value balance into a given [`ValueBalance`]
    /// leaving the other values untouched.
    pub fn set_sprout_value_balance(&mut self, sprout_value_balance: ValueBalance<C>) -> &Self {
        self.sprout = sprout_value_balance.sprout;
        self
    }

    /// Get the sapling amount from the [`ValueBalance`].
    pub fn sapling_amount(&self) -> Amount<C> {
        self.sapling
    }

    /// Insert a sapling value balance into a given [`ValueBalance`]
    /// leaving the other values untouched.
    pub fn set_sapling_value_balance(&mut self, sapling_value_balance: ValueBalance<C>) -> &Self {
        self.sapling = sapling_value_balance.sapling;
        self
    }

    /// Get the orchard amount from the [`ValueBalance`].
    pub fn orchard_amount(&self) -> Amount<C> {
        self.orchard
    }

    /// Insert an orchard value balance into a given [`ValueBalance`]
    /// leaving the other values untouched.
    pub fn set_orchard_value_balance(&mut self, orchard_value_balance: ValueBalance<C>) -> &Self {
        self.orchard = orchard_value_balance.orchard;
        self
    }

    /// Returns the deferred amount.
    pub fn deferred_amount(&self) -> Amount<C> {
        self.deferred
    }

    /// Sets the deferred amount without affecting other amounts.
    pub fn set_deferred_amount(&mut self, deferred_amount: Amount<C>) -> &Self {
        self.deferred = deferred_amount;
        self
    }

    /// Get the ironwood amount from the [`ValueBalance`].
    pub fn ironwood_amount(&self) -> Amount<C> {
        self.ironwood
    }

    /// Insert an ironwood value balance into a given [`ValueBalance`]
    /// leaving the other values untouched.
    pub fn set_ironwood_value_balance(&mut self, ironwood_value_balance: ValueBalance<C>) -> &Self {
        self.ironwood = ironwood_value_balance.ironwood;
        self
    }

    /// Returns the Network Sustainability Mechanism amount, `NSMValueBalance`.
    pub fn nsm_amount(&self) -> Amount<C> {
        self.nsm
    }

    /// Sets the Network Sustainability Mechanism amount without affecting other amounts.
    pub fn set_nsm_amount(&mut self, nsm_amount: Amount<C>) -> &Self {
        self.nsm = nsm_amount;
        self
    }

    /// Returns the Future Dev and Legal Defense Fund Lockbox amount.
    pub fn fdldf_amount(&self) -> Amount<C> {
        self.fdldf
    }

    /// Sets the Future Dev and Legal Defense Fund Lockbox amount independently of the other pools.
    pub fn set_fdldf_amount(&mut self, amount: Amount<C>) -> &Self {
        self.fdldf = amount;
        self
    }

    /// Creates a [`ValueBalance`] where all the pools are zero.
    pub fn zero() -> Self {
        let zero = Amount::zero();
        Self {
            transparent: zero,
            sprout: zero,
            sapling: zero,
            orchard: zero,
            deferred: zero,
            ironwood: zero,
            nsm: zero,
            fdldf: zero,
        }
    }

    /// Returns the sum of all chain value pool balances, `IssuedSupply`.
    ///
    /// The NSM value balance is not a chain value pool: it counts value that is not in circulation,
    /// so it is excluded here and from the `MAX_MONEY` check on the issued supply.
    pub fn total(self) -> Result<Amount<C>, amount::Error> {
        let total: i128 = [
            self.transparent,
            self.sprout,
            self.sapling,
            self.orchard,
            self.deferred,
            self.ironwood,
            self.fdldf,
        ]
        .into_iter()
        .map(|amount| i128::from(amount.zatoshis()))
        .sum();

        Amount::try_from(total)
    }

    /// Convert this value balance to a different ValueBalance type,
    /// if it satisfies the new constraint
    pub fn constrain<C2>(self) -> Result<ValueBalance<C2>, ValueBalanceError>
    where
        C2: Constraint,
    {
        Ok(ValueBalance::<C2> {
            transparent: self.transparent.constrain().map_err(Transparent)?,
            sprout: self.sprout.constrain().map_err(Sprout)?,
            sapling: self.sapling.constrain().map_err(Sapling)?,
            orchard: self.orchard.constrain().map_err(Orchard)?,
            deferred: self.deferred.constrain().map_err(Deferred)?,
            ironwood: self.ironwood.constrain().map_err(Ironwood)?,
            nsm: self.nsm.constrain().map_err(Nsm)?,
            fdldf: self.fdldf.constrain().map_err(Fdldf)?,
        })
    }
}

impl ValueBalance<NegativeAllowed> {
    /// Assumes that this value balance is a non-coinbase transaction value balance,
    /// and returns the remaining value in the transaction value pool.
    ///
    /// # Consensus
    ///
    /// > The remaining value in the transparent transaction value pool MUST be nonnegative.
    ///
    /// <https://zips.z.cash/protocol/protocol.pdf#transactions>
    ///
    /// This rule applies to Block and Mempool transactions.
    ///
    /// Design: <https://github.com/ZcashFoundation/zebra/blob/main/book/src/dev/rfcs/0012-value-pools.md#definitions>
    pub fn remaining_transaction_value(&self) -> Result<Amount<NonNegative>, amount::Error> {
        // Calculated by summing the transparent, sprout, sapling, orchard, ironwood, and ZIP 233
        // NSM value balances, as specified in:
        // https://zebra.zfnd.org/dev/rfcs/0012-value-pools.html#definitions
        //
        // The ironwood bundle (NU6.3 onward) contributes to the transaction value pool exactly
        // like the orchard bundle; it is zero for transactions without an ironwood bundle.
        //
        // From NU8 onward, a V7 transaction's ZIP 233 NSM delta is nonpositive (`-zip233_amount`):
        // value removed from circulation leaves the transparent transaction value pool and is not
        // available as a miner fee. It is zero before V7, preserving the existing checked `Amount`
        // prefix-sum behavior for pre-V7 transactions.
        //
        // This will error if the remaining value in the transaction value pool is negative.
        (self.transparent + self.sprout + self.sapling + self.orchard + self.ironwood + self.nsm)?
            .constrain::<NonNegative>()
    }
}

impl ValueBalance<NonNegative> {
    /// Returns the sum of this value balance, and the chain value pool changes in `transaction`.
    ///
    /// `outputs` must contain the [`transparent::Output`]s of every input in this transaction,
    /// including UTXOs created by earlier transactions in its block.
    ///
    /// Note: the chain value pool has the opposite sign to the transaction
    /// value pool.
    ///
    /// # Consensus
    ///
    /// > If any of the "Sprout chain value pool balance", "Sapling chain value pool balance", or
    /// > "Orchard chain value pool balance" would become negative in the block chain created
    /// > as a result of accepting a block, then all nodes MUST reject the block as invalid.
    /// >
    /// > Nodes MAY relay transactions even if one or more of them cannot be mined due to the
    /// > aforementioned restriction.
    ///
    /// <https://zips.z.cash/zip-0209#specification>
    ///
    /// Since this consensus rule is optional for mempool transactions,
    /// Zebra does not check it in the mempool transaction verifier.
    #[cfg(any(test, feature = "proptest-impl"))]
    pub fn add_transaction(
        self,
        transaction: impl Borrow<Transaction>,
        utxos: &HashMap<transparent::OutPoint, transparent::Output>,
    ) -> Result<ValueBalance<NonNegative>, ValueBalanceError> {
        use std::ops::Neg;

        // the chain pool (unspent outputs) has the opposite sign to
        // transaction value balances (inputs - outputs)
        let tx = transaction.borrow();
        let transparent = tx.transparent_value_balance_from_outputs(utxos)?;
        let sprout = tx.sprout_value_balance()?;
        let sapling = tx.sapling_value_balance();
        let orchard = tx.orchard_value_balance();
        let ironwood = tx.ironwood_value_balance();
        let nsm = tx.nsm_value_balance();
        let chain_value_pool_change =
            (transparent + sprout + sapling + orchard + ironwood + nsm)?.neg();

        self.add_chain_value_pool_change(chain_value_pool_change)
    }

    /// Returns the sum of this value balance, and the chain value pool change in `input`.
    ///
    /// `outputs` must contain the [`transparent::Output`] spent by `input`,
    /// (including UTXOs created by earlier transactions in its block).
    ///
    /// Note: the chain value pool has the opposite sign to the transaction
    /// value pool. Inputs remove value from the chain value pool.
    #[cfg(any(test, feature = "proptest-impl"))]
    pub fn add_transparent_input(
        self,
        input: impl Borrow<transparent::Input>,
        utxos: &HashMap<transparent::OutPoint, transparent::Output>,
    ) -> Result<ValueBalance<NonNegative>, ValueBalanceError> {
        use std::ops::Neg;

        // the chain pool (unspent outputs) has the opposite sign to
        // transaction value balances (inputs - outputs)
        let transparent_value_pool_change = input.borrow().value_from_outputs(utxos).neg();
        let transparent_value_pool_change =
            ValueBalance::from_transparent_amount(transparent_value_pool_change);

        self.add_chain_value_pool_change(transparent_value_pool_change)
    }

    /// Returns the sum of this value balance, and the given `chain_value_pool_change`.
    ///
    /// Note that the chain value pool has the opposite sign to the transaction value pool.
    ///
    /// # Consensus
    ///
    /// > If the Sprout chain value pool balance would become negative in the block chain
    /// > created as a result of accepting a block, then all nodes MUST reject the block as invalid.
    ///
    /// <https://zips.z.cash/protocol/protocol.pdf#joinsplitbalance>
    ///
    /// > If the Sapling chain value pool balance would become negative in the block chain
    /// > created as a result of accepting a block, then all nodes MUST reject the block as invalid.
    ///
    /// <https://zips.z.cash/protocol/protocol.pdf#saplingbalance>
    ///
    /// > If the Orchard chain value pool balance would become negative in the block chain
    /// > created as a result of accepting a block , then all nodes MUST reject the block as invalid.
    ///
    /// <https://zips.z.cash/protocol/protocol.pdf#orchardbalance>
    ///
    /// > If any of the "Sprout chain value pool balance", "Sapling chain value pool balance", or
    /// > "Orchard chain value pool balance" would become negative in the block chain created
    /// > as a result of accepting a block, then all nodes MUST reject the block as invalid.
    ///
    /// <https://zips.z.cash/zip-0209#specification>
    ///
    /// Zebra also checks that the transparent value pool is non-negative.
    /// In Zebra, we define this pool as the sum of all unspent transaction outputs.
    /// (Despite their encoding as an `int64`, transparent output values must be non-negative.)
    ///
    /// This is a consensus rule derived from Bitcoin:
    ///
    /// > because a UTXO can only be spent once,
    /// > the full value of the included UTXOs must be spent or given to a miner as a transaction fee.
    ///
    /// <https://developer.bitcoin.org/devguide/transactions.html#transaction-fees-and-change>
    ///
    /// We implement the consensus rules above by constraining the returned value balance to
    /// [`ValueBalance<NonNegative>`].
    #[allow(clippy::unwrap_in_result)]
    pub fn add_chain_value_pool_change(
        self,
        chain_value_pool_change: ValueBalance<NegativeAllowed>,
    ) -> Result<ValueBalance<NonNegative>, ValueBalanceError> {
        let mut chain_value_pool = self
            .constrain::<NegativeAllowed>()
            .expect("conversion from NonNegative to NegativeAllowed is always valid");
        chain_value_pool = (chain_value_pool + chain_value_pool_change)?;

        // # Consensus
        //
        // > [NU7 onward] If NSMValueBalance(height) would become negative in the block chain created
        // > as a result of accepting a block at height, then all nodes MUST reject the block as
        // > invalid.
        //
        // https://zips.z.cash/zip-0237
        //
        // The `nsm` balance is constrained non-negative here with the pools. The additional block
        // subsidy is at most the balance it is calculated from, so this cannot fail by construction.
        let chain_value_pool = chain_value_pool.constrain::<NonNegative>()?;

        // The sum of all chain value pools is the total monetary base, which consensus caps at
        // `MAX_MONEY`. Reject any change that would push the chain value pool total over that cap.
        chain_value_pool.total().map_err(ValueBalanceError::Total)?;

        Ok(chain_value_pool)
    }

    /// Create a fake value pool for testing purposes.
    ///
    /// The resulting [`ValueBalance`] has `MAX_MONEY / 8` on the transparent, Sprout, Sapling,
    /// Orchard, and Ironwood pools; the deferred pool is zero. This keeps the total within the
    /// valid `Amount` range (see [`ValueBalance::total`]), while leaving headroom for value pool
    /// changes that tests commit on top of it.
    #[cfg(any(test, feature = "proptest-impl"))]
    pub fn fake_populated_pool() -> ValueBalance<NonNegative> {
        let mut fake_value_pool = ValueBalance::zero();

        let fake_transparent_value_balance =
            ValueBalance::from_transparent_amount(Amount::try_from(MAX_MONEY / 8).unwrap());
        let fake_sprout_value_balance =
            ValueBalance::from_sprout_amount(Amount::try_from(MAX_MONEY / 8).unwrap());
        let fake_sapling_value_balance =
            ValueBalance::from_sapling_amount(Amount::try_from(MAX_MONEY / 8).unwrap());
        let fake_orchard_value_balance =
            ValueBalance::from_orchard_amount(Amount::try_from(MAX_MONEY / 8).unwrap());
        let fake_ironwood_value_balance =
            ValueBalance::from_ironwood_amount(Amount::try_from(MAX_MONEY / 8).unwrap());

        fake_value_pool.set_transparent_value_balance(fake_transparent_value_balance);
        fake_value_pool.set_sprout_value_balance(fake_sprout_value_balance);
        fake_value_pool.set_sapling_value_balance(fake_sapling_value_balance);
        fake_value_pool.set_orchard_value_balance(fake_orchard_value_balance);
        fake_value_pool.set_ironwood_value_balance(fake_ironwood_value_balance);

        fake_value_pool
    }

    /// To byte array.
    ///
    /// Each new pool is appended after the previous ones, so records written by earlier Zebra
    /// versions (32, 40, 48, or 56 bytes) remain parsable by [`Self::from_bytes`].
    pub fn to_bytes(self) -> [u8; SERIALIZED_SIZE] {
        let mut bytes = [0; SERIALIZED_SIZE];
        for (destination, amount) in bytes.as_chunks_mut::<8>().0.iter_mut().zip([
            self.transparent,
            self.sprout,
            self.sapling,
            self.orchard,
            self.deferred,
            self.ironwood,
            self.nsm,
            self.fdldf,
        ]) {
            *destination = amount.to_bytes();
        }
        bytes
    }

    /// From byte array.
    ///
    /// Accepts 32-byte (pre-`deferred`), 40-byte (pre-`ironwood`), 48-byte (pre-`nsm`),
    /// 56-byte (pre-FDLDF), and 64-byte records; missing trailing pools default to zero.
    #[allow(clippy::unwrap_in_result)]
    pub fn from_bytes(bytes: &[u8]) -> Result<ValueBalance<NonNegative>, ValueBalanceError> {
        let bytes_length = bytes.len();

        // Return an error early if bytes don't have the right length instead of panicking later.
        // Each pool is 8 bytes, and records start at the 32-byte pre-`deferred` width.
        if !(32..=SERIALIZED_SIZE).contains(&bytes_length) || !bytes_length.is_multiple_of(8) {
            return Err(Unparsable);
        }

        let transparent = Amount::from_bytes(
            bytes[0..8]
                .try_into()
                .expect("transparent amount should be parsable"),
        )
        .map_err(Transparent)?;

        let sprout = Amount::from_bytes(
            bytes[8..16]
                .try_into()
                .expect("sprout amount should be parsable"),
        )
        .map_err(Sprout)?;

        let sapling = Amount::from_bytes(
            bytes[16..24]
                .try_into()
                .expect("sapling amount should be parsable"),
        )
        .map_err(Sapling)?;

        let orchard = Amount::from_bytes(
            bytes[24..32]
                .try_into()
                .expect("orchard amount should be parsable"),
        )
        .map_err(Orchard)?;

        let deferred = match bytes_length {
            32 => Amount::zero(),
            _ => Amount::from_bytes(
                bytes[32..40]
                    .try_into()
                    .expect("deferred amount should be parsable"),
            )
            .map_err(Deferred)?,
        };

        let ironwood = match bytes_length {
            32 | 40 => Amount::zero(),
            _ => Amount::from_bytes(
                bytes[40..48]
                    .try_into()
                    .expect("ironwood amount should be parsable"),
            )
            .map_err(Ironwood)?,
        };

        let nsm = match bytes_length {
            56 | 64 => Amount::from_bytes(
                bytes[48..56]
                    .try_into()
                    .expect("NSM amount should be parsable"),
            )
            .map_err(Nsm)?,
            _ => Amount::zero(),
        };

        let fdldf = if bytes_length == 64 {
            Amount::from_bytes(
                bytes[56..64]
                    .try_into()
                    .expect("FDLDF occupies eight bytes"),
            )
            .map_err(Fdldf)?
        } else {
            Amount::zero()
        };

        Ok(ValueBalance {
            transparent,
            sprout,
            sapling,
            orchard,
            deferred,
            ironwood,
            nsm,
            fdldf,
        })
    }
}

#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
/// Errors that can be returned when validating a [`ValueBalance`]
pub enum ValueBalanceError {
    /// transparent amount error {0}
    Transparent(amount::Error),

    /// sprout amount error {0}
    Sprout(amount::Error),

    /// sapling amount error {0}
    Sapling(amount::Error),

    /// orchard amount error {0}
    Orchard(amount::Error),

    /// deferred amount error {0}
    Deferred(amount::Error),

    /// ironwood amount error {0}
    Ironwood(amount::Error),

    /// NSM amount error {0}
    Nsm(amount::Error),

    /// FDLDF amount error {0}
    Fdldf(amount::Error),

    /// Failed to calculate the parent-funded subsidy for a scheduled deposit.
    BlockSubsidy(#[source] SubsidyError),

    /// total amount error {0}
    Total(amount::Error),

    /// ValueBalance is unparsable
    Unparsable,
}

impl fmt::Display for ValueBalanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&match self {
            Transparent(e) => format!("transparent amount err: {e}"),
            Sprout(e) => format!("sprout amount err: {e}"),
            Sapling(e) => format!("sapling amount err: {e}"),
            Orchard(e) => format!("orchard amount err: {e}"),
            Deferred(e) => format!("deferred amount err: {e}"),
            Ironwood(e) => format!("ironwood amount err: {e}"),
            Nsm(e) => format!("NSM amount err: {e}"),
            Fdldf(e) => format!("FDLDF amount err: {e}"),
            BlockSubsidy(_) => "failed to calculate block subsidy".to_string(),
            Total(e) => format!("total amount err: {e}"),
            Unparsable => "value balance is unparsable".to_string(),
        })
    }
}

impl<C> std::ops::Add for ValueBalance<C>
where
    C: Constraint,
{
    type Output = Result<ValueBalance<C>, ValueBalanceError>;
    fn add(self, rhs: ValueBalance<C>) -> Self::Output {
        Ok(ValueBalance::<C> {
            transparent: (self.transparent + rhs.transparent).map_err(Transparent)?,
            sprout: (self.sprout + rhs.sprout).map_err(Sprout)?,
            sapling: (self.sapling + rhs.sapling).map_err(Sapling)?,
            orchard: (self.orchard + rhs.orchard).map_err(Orchard)?,
            deferred: (self.deferred + rhs.deferred).map_err(Deferred)?,
            ironwood: (self.ironwood + rhs.ironwood).map_err(Ironwood)?,
            nsm: (self.nsm + rhs.nsm).map_err(Nsm)?,
            fdldf: (self.fdldf + rhs.fdldf).map_err(Fdldf)?,
        })
    }
}

impl<C> std::ops::Add<ValueBalance<C>> for Result<ValueBalance<C>, ValueBalanceError>
where
    C: Constraint,
{
    type Output = Result<ValueBalance<C>, ValueBalanceError>;
    fn add(self, rhs: ValueBalance<C>) -> Self::Output {
        self? + rhs
    }
}

impl<C> std::ops::Add<Result<ValueBalance<C>, ValueBalanceError>> for ValueBalance<C>
where
    C: Constraint,
{
    type Output = Result<ValueBalance<C>, ValueBalanceError>;

    fn add(self, rhs: Result<ValueBalance<C>, ValueBalanceError>) -> Self::Output {
        self + rhs?
    }
}

impl<C> std::ops::AddAssign<ValueBalance<C>> for Result<ValueBalance<C>, ValueBalanceError>
where
    ValueBalance<C>: Copy,
    C: Constraint,
{
    fn add_assign(&mut self, rhs: ValueBalance<C>) {
        if let Ok(lhs) = *self {
            *self = lhs + rhs;
        }
    }
}

impl<C> std::ops::Sub for ValueBalance<C>
where
    C: Constraint,
{
    type Output = Result<ValueBalance<C>, ValueBalanceError>;
    fn sub(self, rhs: ValueBalance<C>) -> Self::Output {
        Ok(ValueBalance::<C> {
            transparent: (self.transparent - rhs.transparent).map_err(Transparent)?,
            sprout: (self.sprout - rhs.sprout).map_err(Sprout)?,
            sapling: (self.sapling - rhs.sapling).map_err(Sapling)?,
            orchard: (self.orchard - rhs.orchard).map_err(Orchard)?,
            deferred: (self.deferred - rhs.deferred).map_err(Deferred)?,
            ironwood: (self.ironwood - rhs.ironwood).map_err(Ironwood)?,
            nsm: (self.nsm - rhs.nsm).map_err(Nsm)?,
            fdldf: (self.fdldf - rhs.fdldf).map_err(Fdldf)?,
        })
    }
}
impl<C> std::ops::Sub<ValueBalance<C>> for Result<ValueBalance<C>, ValueBalanceError>
where
    C: Constraint,
{
    type Output = Result<ValueBalance<C>, ValueBalanceError>;
    fn sub(self, rhs: ValueBalance<C>) -> Self::Output {
        self? - rhs
    }
}

impl<C> std::ops::Sub<Result<ValueBalance<C>, ValueBalanceError>> for ValueBalance<C>
where
    C: Constraint,
{
    type Output = Result<ValueBalance<C>, ValueBalanceError>;

    fn sub(self, rhs: Result<ValueBalance<C>, ValueBalanceError>) -> Self::Output {
        self - rhs?
    }
}

impl<C> std::ops::SubAssign<ValueBalance<C>> for Result<ValueBalance<C>, ValueBalanceError>
where
    ValueBalance<C>: Copy,
    C: Constraint,
{
    fn sub_assign(&mut self, rhs: ValueBalance<C>) {
        if let Ok(lhs) = *self {
            *self = lhs - rhs;
        }
    }
}

impl<C> std::iter::Sum<ValueBalance<C>> for Result<ValueBalance<C>, ValueBalanceError>
where
    C: Constraint + Copy,
{
    fn sum<I: Iterator<Item = ValueBalance<C>>>(mut iter: I) -> Self {
        iter.try_fold(ValueBalance::zero(), |acc, value_balance| {
            acc + value_balance
        })
    }
}

impl<'amt, C> std::iter::Sum<&'amt ValueBalance<C>> for Result<ValueBalance<C>, ValueBalanceError>
where
    C: Constraint + std::marker::Copy + 'amt,
{
    fn sum<I: Iterator<Item = &'amt ValueBalance<C>>>(iter: I) -> Self {
        iter.copied().sum()
    }
}

impl<C> std::ops::Neg for ValueBalance<C>
where
    C: Constraint,
{
    type Output = ValueBalance<NegativeAllowed>;

    fn neg(self) -> Self::Output {
        ValueBalance::<NegativeAllowed> {
            transparent: self.transparent.neg(),
            sprout: self.sprout.neg(),
            sapling: self.sapling.neg(),
            orchard: self.orchard.neg(),
            deferred: self.deferred.neg(),
            ironwood: self.ironwood.neg(),
            nsm: self.nsm.neg(),
            fdldf: self.fdldf.neg(),
        }
    }
}
