//! Contains code that interfaces with the zcash_primitives crate from
//! librustzcash.

use std::{io, ops::Deref, sync::Arc};

use zcash_primitives::transaction::{self as zp_tx, sighash::PrecomputedSighashData};
use zcash_protocol::value::{BalanceError, ZatBalance, Zatoshis};
use zcash_script::script;

use crate::{
    amount::{Amount, NonNegative},
    serialization::ZcashSerialize,
    transaction::{HashType, SigHash},
    transparent::{self, Script},
    Error,
};

use crate::{parameters::NetworkUpgrade, transaction::Transaction};

// TODO: move copied and modified code to a separate module.
//
// Used by boilerplate code below.

/// The outpoint and coin that each legacy input spends, in legacy input order.
type LegacySpentOutputs = Vec<(
    zcash_transparent::bundle::OutPoint,
    zcash_transparent::bundle::TxOut<Zatoshis>,
)>;

/// The outpoint and post-quantum (PQ) coin that each PQ input spends, in PQ input order.
type PqSpentOutputs = Vec<(
    zcash_transparent::bundle::OutPoint,
    zcash_transparent::bundle::pq::Output<Zatoshis>,
)>;

#[derive(Clone, Debug)]
struct TransparentAuth {
    /// The outpoint and coin that each legacy input spends, in legacy input order.
    inputs: Arc<LegacySpentOutputs>,
}

impl zcash_transparent::bundle::Authorization for TransparentAuth {
    type ScriptSig = zcash_transparent::address::Script;
}

impl zcash_transparent::sighash::TransparentAuthorizingContext<Zatoshis> for TransparentAuth {
    fn spent_outputs<'a>(
        &'a self,
    ) -> impl ExactSizeIterator<
        Item = (
            &'a zcash_transparent::bundle::OutPoint,
            &'a zcash_transparent::bundle::TxOut<Zatoshis>,
        ),
    >
    where
        Zatoshis: 'a,
    {
        self.inputs
            .iter()
            .map(|(outpoint, output)| (outpoint, output))
    }
}

// Boilerplate mostly copied from `zcash/src/rust/src/transaction_ffi.rs` which is required
// to compute sighash.
// TODO: remove/change if they improve the API to not require this.

struct MapTransparent {
    auth: TransparentAuth,
}

impl zcash_transparent::bundle::MapAuth<zcash_transparent::bundle::Authorized, TransparentAuth>
    for MapTransparent
{
    fn map_script_sig(
        &self,
        s: <zcash_transparent::bundle::Authorized as zcash_transparent::bundle::Authorization>::ScriptSig,
    ) -> <TransparentAuth as zcash_transparent::bundle::Authorization>::ScriptSig {
        s
    }

    fn map_authorization(&self, _: zcash_transparent::bundle::Authorized) -> TransparentAuth {
        // TODO: This map should consume self, so we can move self.auth
        self.auth.clone()
    }
}

struct IdentityMap;

impl
    zp_tx::components::sapling::MapAuth<
        sapling_crypto::bundle::Authorized,
        sapling_crypto::bundle::Authorized,
    > for IdentityMap
{
    fn map_spend_proof(
        &mut self,
        p: <sapling_crypto::bundle::Authorized as sapling_crypto::bundle::Authorization>::SpendProof,
    ) -> <sapling_crypto::bundle::Authorized as sapling_crypto::bundle::Authorization>::SpendProof
    {
        p
    }

    fn map_output_proof(
        &mut self,
        p: <sapling_crypto::bundle::Authorized as sapling_crypto::bundle::Authorization>::OutputProof,
    ) -> <sapling_crypto::bundle::Authorized as sapling_crypto::bundle::Authorization>::OutputProof
    {
        p
    }

    fn map_auth_sig(
        &mut self,
        s: <sapling_crypto::bundle::Authorized as sapling_crypto::bundle::Authorization>::AuthSig,
    ) -> <sapling_crypto::bundle::Authorized as sapling_crypto::bundle::Authorization>::AuthSig
    {
        s
    }

    fn map_authorization(
        &mut self,
        a: sapling_crypto::bundle::Authorized,
    ) -> sapling_crypto::bundle::Authorized {
        a
    }
}

impl zp_tx::components::orchard::MapAuth<orchard::bundle::Authorized, orchard::bundle::Authorized>
    for IdentityMap
{
    fn map_spend_auth(
        &self,
        s: <orchard::bundle::Authorized as orchard::bundle::Authorization>::SpendAuth,
    ) -> <orchard::bundle::Authorized as orchard::bundle::Authorization>::SpendAuth {
        s
    }

    fn map_authorization(&self, a: orchard::bundle::Authorized) -> orchard::bundle::Authorized {
        a
    }
}

#[derive(Debug)]
struct PrecomputedAuth {}

impl zp_tx::Authorization for PrecomputedAuth {
    type TransparentAuth = TransparentAuth;
    type SaplingAuth = sapling_crypto::bundle::Authorized;
    type OrchardAuth = orchard::bundle::Authorized;

    #[cfg(zcash_unstable = "zfuture")]
    type TzeAuth = zp_tx::components::tze::Authorized;
}

// End of (mostly) copied code

/// Convert a Zebra transparent::Output into a librustzcash one.
impl TryFrom<&transparent::Output> for zcash_transparent::bundle::TxOut<Zatoshis> {
    type Error = io::Error;

    #[allow(clippy::unwrap_in_result)]
    fn try_from(output: &transparent::Output) -> Result<Self, Self::Error> {
        let serialized_output_bytes = output
            .zcash_serialize_to_vec()
            .expect("zcash_primitives and Zebra transparent output formats must be compatible");

        zp_tx::components::transparent::read_txout(&mut serialized_output_bytes.as_slice())
    }
}

/// Convert a Zebra transparent::Output into a librustzcash one.
impl TryFrom<transparent::Output> for zcash_transparent::bundle::TxOut<Zatoshis> {
    type Error = io::Error;

    // The borrow is actually needed to use TryFrom<&transparent::Output>
    #[allow(clippy::needless_borrow)]
    fn try_from(output: transparent::Output) -> Result<Self, Self::Error> {
        (&output).try_into()
    }
}

/// Convert a Zebra non-negative Amount into a librustzcash one.
impl TryFrom<Amount<NonNegative>> for zcash_protocol::value::Zatoshis {
    type Error = BalanceError;

    fn try_from(amount: Amount<NonNegative>) -> Result<Self, Self::Error> {
        zcash_protocol::value::Zatoshis::from_nonnegative_i64(amount.into())
    }
}

impl TryFrom<Amount> for ZatBalance {
    type Error = BalanceError;

    fn try_from(amount: Amount) -> Result<Self, Self::Error> {
        ZatBalance::from_i64(amount.into())
    }
}

/// Convert a Zebra Script into a librustzcash one.
impl From<&Script> for zcash_transparent::address::Script {
    fn from(script: &Script) -> Self {
        zcash_transparent::address::Script(script::Code(script.as_raw_bytes().to_vec()))
    }
}

/// Convert a Zebra Script into a librustzcash one.
impl From<Script> for zcash_transparent::address::Script {
    // The borrow is actually needed to use From<&Script>
    #[allow(clippy::needless_borrow)]
    fn from(script: Script) -> Self {
        (&script).into()
    }
}

/// The number of transparent inputs, post-quantum (PQ) inputs, Sapling spends, Orchard actions or
/// Ironwood actions whose position a V7 signature hash can encode: [ZIP 248] gives the position
/// two bytes.
///
/// [ZIP 248]: https://zips.z.cash/zip-0248#variant-0-signature-digest
const MAX_V7_SIGNATURE_POSITIONS: usize = 1 << 16;

/// Returns an error if a V7 signature hash can't encode the position of each transparent input,
/// PQ input, Sapling spend, Orchard action and Ironwood action of `data`. `zcash_primitives` has
/// no signature hash for such a position, and Zebra panics if it asks for one.
///
/// No [`Transaction`] has one today. `zcash_primitives` limits each bundle of a V7 transaction
/// to the size of a block when it reads or freezes the transaction, and the effecting data
/// alone takes 40 bytes for a transparent or PQ input, 96 for a Sapling spend and 820 for an
/// action, so there are at most 50,000 of any of them. This check does not rely on those sizes.
pub(crate) fn check_v7_signature_positions(
    data: &zp_tx::TransactionData<zp_tx::Authorized>,
) -> Result<(), Error> {
    let counts = [
        data.transparent_bundle()
            .map_or(0, |bundle| bundle.vin().len()),
        data.transparent_bundle()
            .map_or(0, |bundle| bundle.pq_inputs().len()),
        data.sapling_bundle()
            .map_or(0, |bundle| bundle.shielded_spends().len()),
        data.orchard_bundle()
            .map_or(0, |bundle| bundle.actions().len()),
        data.ironwood_bundle()
            .map_or(0, |bundle| bundle.actions().len()),
    ];
    if counts
        .into_iter()
        .any(|count| count > MAX_V7_SIGNATURE_POSITIONS)
    {
        return Err(Error::Conversion(format!(
            "a V7 signature hash can't encode a position past {MAX_V7_SIGNATURE_POSITIONS}, but \
             the transaction has {counts:?} transparent inputs, PQ inputs, Sapling spends, \
             Orchard actions and Ironwood actions"
        )));
    }

    Ok(())
}

/// Precomputed data used for sighash or txid computation.
#[derive(Debug)]
pub(crate) struct PrecomputedTxData {
    /// The transaction, and the digests that every signature hash of it commits to.
    ///
    /// Computing these once per transaction keeps the cost of computing the signature
    /// hashes of all of its inputs linear in the number of inputs.
    digests: PrecomputedDigests,
    all_previous_outputs: Arc<Vec<transparent::Output>>,
}

/// The digests of a transaction that its signature hashes commit to.
#[derive(Debug)]
enum PrecomputedDigests {
    /// A transaction before V7, with the ZIP 143 or ZIP 244 digests.
    ///
    /// Both variants hold the transaction data inline, so both are boxed.
    PreV7(Box<PrecomputedSighashData<PrecomputedAuth>>),
    /// A V7 transaction, with the [ZIP 248] digests.
    ///
    /// [ZIP 248]: https://zips.z.cash/zip-0248#variant-0-signature-digest
    V7(Box<V7Digests>),
}

/// A V7 transaction, and the [ZIP 248] digests that its signature hashes commit to.
///
/// [ZIP 248]: https://zips.z.cash/zip-0248#variant-0-signature-digest
#[derive(Debug)]
struct V7Digests {
    /// The transaction.
    tx: zp_tx::TransactionData<zp_tx::Authorized>,
    /// The digests that every signature hash of the transaction commits to.
    sighash_data: zp_tx::sighash::V7SighashData,
}

impl PrecomputedTxData {
    /// Computes the data used for sighash or txid computation.
    ///
    /// For V4 transactions, uses the network upgrade's consensus branch ID for the sighash,
    /// which must match the branch ID used when the transaction was signed.
    ///
    /// `pq_spent_outputs` holds the outpoint and post-quantum (PQ) coin that each PQ input of `tx`
    /// spends, in PQ input order. Every V7 signature hash commits to the coins, and
    /// `zcash_primitives` checks each outpoint against its input.
    ///
    /// Returns an error if `nu` doesn't have a valid consensus branch ID, or if a V5 or later
    /// transaction isn't given one previous output for each transparent input and one PQ coin
    /// for each PQ input.
    pub(crate) fn new(
        tx: &Transaction,
        nu: NetworkUpgrade,
        all_previous_outputs: Arc<Vec<transparent::Output>>,
        pq_spent_outputs: Arc<Vec<(transparent::OutPoint, transparent::PqOutput)>>,
    ) -> Result<PrecomputedTxData, Error> {
        let branch_id = nu
            .branch_id()
            .and_then(|cbid| zcash_protocol::consensus::BranchId::try_from(cbid).ok())
            .ok_or(Error::InvalidConsensusBranchId)?;

        // For V5+ transactions, the branch_id is embedded and must match.
        // For V4 transactions, use the network upgrade's branch_id for the sighash.
        let tx_branch_id = tx.inner().deref().consensus_branch_id();
        if tx.version() >= 5 && tx_branch_id != branch_id {
            return Err(Error::InvalidConsensusBranchId);
        }

        Self::from_transaction_with_branch_id(tx, branch_id, all_previous_outputs, pq_spent_outputs)
    }

    /// Computes precomputed sighash data with an explicit consensus branch ID.
    ///
    /// Clones the transaction to get an owned `TransactionData` for `map_authorization`,
    /// reconstructing with the correct `branch_id` for V1-V4 sighash computation.
    ///
    /// Returns an error for a V7 transaction with more transparent inputs, post-quantum inputs,
    /// Sapling spends, Orchard actions or Ironwood actions than [`MAX_V7_SIGNATURE_POSITIONS`].
    fn from_transaction_with_branch_id(
        tx: &crate::transaction::Transaction,
        branch_id: zcash_protocol::consensus::BranchId,
        all_previous_outputs: Arc<Vec<transparent::Output>>,
        pq_spent_outputs: Arc<Vec<(transparent::OutPoint, transparent::PqOutput)>>,
    ) -> Result<PrecomputedTxData, Error> {
        // Clone the transaction to get an owned TransactionData we can transform.
        //
        // The rebuild must preserve every bundle: losing the Ironwood one would leave
        // `PrecomputedTxData::ironwood_bundle` empty, and the verifier queues an Ironwood proof
        // check only when that returns `Some`.
        let data = tx.inner().clone().into_data();

        // `zcash_primitives` pairs each spent coin with an outpoint, and refuses a list whose
        // length or outpoints don't match the inputs. Zebra's callers give the legacy coins in
        // legacy input order, so they get the outpoints of the inputs. The PQ coins come with
        // the outpoints the caller found them at, so a caller that loads them in the wrong order
        // gets an error instead of a wrong signature hash.
        let legacy_inputs = data
            .transparent_bundle()
            .map(|bundle| bundle.vin())
            .unwrap_or_default();
        // From V5, every transparent signature hash commits to the outputs that all the inputs
        // spend. Earlier signature hashes commit only to the output that their input spends, so
        // callers can give fewer. A coinbase input spends no output, so a coinbase transaction
        // is given none.
        let commits_to_every_input = !matches!(
            data.version(),
            zp_tx::TxVersion::Sprout(_) | zp_tx::TxVersion::V3 | zp_tx::TxVersion::V4
        );
        if commits_to_every_input
            && all_previous_outputs.len() != legacy_inputs.len()
            && !(tx.is_coinbase() && all_previous_outputs.is_empty())
        {
            return Err(Error::Conversion(format!(
                "a transaction with {} transparent inputs was given {} previous outputs",
                legacy_inputs.len(),
                all_previous_outputs.len(),
            )));
        }
        let legacy_spent_outputs: LegacySpentOutputs = legacy_inputs
            .iter()
            .zip(all_previous_outputs.iter())
            .map(|(input, output)| Ok((input.prevout().clone(), output.try_into()?)))
            .collect::<Result<_, io::Error>>()
            .map_err(|error| Error::Conversion(error.to_string()))?;

        // `tx.version()` is also 7 for a pre-Overwinter transaction whose header says 7, which
        // is not a V7 transaction.
        let digests = if data.version() == zp_tx::TxVersion::V7 {
            // A V7 transaction keeps its own data: its branch ID needs no correction, because
            // `new` checked that it matches.
            check_v7_signature_positions(&data)?;

            let pq_spent_outputs: PqSpentOutputs = pq_spent_outputs
                .iter()
                .map(|(outpoint, coin)| {
                    zcash_transparent::bundle::pq::Output::try_from(*coin)
                        .map(|coin| {
                            (
                                zcash_transparent::bundle::OutPoint::new(
                                    outpoint.hash.0,
                                    outpoint.index,
                                ),
                                coin,
                            )
                        })
                        .map_err(|error| Error::Conversion(error.to_string()))
                })
                .collect::<Result<_, _>>()?;
            let spent_outputs = zcash_transparent::sighash::TransparentSigningContext::new(
                legacy_spent_outputs,
                pq_spent_outputs,
            );
            let sighash_data =
                zp_tx::sighash::V7SighashData::from_transaction(&data, &(), &spent_outputs)
                    .map_err(|error| Error::Conversion(error.to_string()))?;

            PrecomputedDigests::V7(Box::new(V7Digests {
                tx: data,
                sighash_data,
            }))
        } else {
            // Only V7 transactions spend PQ coins.
            if !pq_spent_outputs.is_empty() {
                return Err(Error::Conversion(format!(
                    "a version {} transaction has no post-quantum inputs, but was given {} \
                     spent post-quantum coins",
                    tx.version(),
                    pq_spent_outputs.len(),
                )));
            }

            // Reconstruct with the correct branch_id (the stored value may differ for V1-V4
            // transactions that were parsed without network context).
            let data = crate::transaction::compat::transaction_data_from_parts(
                data.version(),
                branch_id,
                data.lock_time(),
                data.expiry_height(),
                data.transparent_bundle().cloned(),
                data.sprout_bundle().cloned(),
                data.sapling_bundle().cloned(),
                data.orchard_bundle().cloned(),
                data.ironwood_bundle().cloned(),
            );
            let tx_data: zp_tx::TransactionData<PrecomputedAuth> = data.map_authorization(
                MapTransparent {
                    auth: TransparentAuth {
                        inputs: Arc::new(legacy_spent_outputs),
                    },
                },
                IdentityMap,
                IdentityMap,
                #[cfg(zcash_unstable = "zfuture")]
                (),
            );

            PrecomputedDigests::PreV7(Box::new(
                PrecomputedSighashData::new(tx_data, &())
                    .map_err(|error| Error::Conversion(error.to_string()))?,
            ))
        };

        Ok(PrecomputedTxData {
            digests,
            all_previous_outputs,
        })
    }

    /// Returns the Orchard bundle of the transaction.
    pub fn orchard_bundle(
        &self,
    ) -> Option<orchard::bundle::Bundle<orchard::bundle::Authorized, ZatBalance>> {
        match &self.digests {
            PrecomputedDigests::PreV7(sighash_data) => sighash_data.tx().orchard_bundle().cloned(),
            PrecomputedDigests::V7(v7) => v7.tx.orchard_bundle().cloned(),
        }
    }

    /// Returns the Ironwood bundle of the transaction (NU6.3 onward).
    ///
    /// The Ironwood bundle reuses the Orchard bundle type; it differs only by pool (separate tree,
    /// nullifier set, and value balance) and is verified under the NU6.3 Action circuit key.
    pub fn ironwood_bundle(
        &self,
    ) -> Option<orchard::bundle::Bundle<orchard::bundle::Authorized, ZatBalance>> {
        match &self.digests {
            PrecomputedDigests::PreV7(sighash_data) => sighash_data.tx().ironwood_bundle().cloned(),
            PrecomputedDigests::V7(v7) => v7.tx.ironwood_bundle().cloned(),
        }
    }

    /// Returns the Sapling bundle of the transaction.
    pub fn sapling_bundle(
        &self,
    ) -> Option<sapling_crypto::Bundle<sapling_crypto::bundle::Authorized, ZatBalance>> {
        match &self.digests {
            PrecomputedDigests::PreV7(sighash_data) => sighash_data.tx().sapling_bundle().cloned(),
            PrecomputedDigests::V7(v7) => v7.tx.sapling_bundle().cloned(),
        }
    }

    /// Returns the ID of the transaction in the precomputed data, if it is V5 or later.
    #[cfg(test)]
    pub(crate) fn txid(&self) -> Option<crate::transaction::Hash> {
        match &self.digests {
            PrecomputedDigests::PreV7(sighash_data) => {
                let tx = sighash_data.tx();
                let zp_tx::TxDigests::Zip244(digests) = sighash_data.tx_digests() else {
                    return None;
                };

                zp_tx::txid::to_txid(tx.version(), tx.consensus_branch_id(), digests)
                    .map(|txid| crate::transaction::Hash(*txid.as_ref()))
            }
            PrecomputedDigests::V7(v7) => {
                Some(crate::transaction::Hash(*v7.sighash_data.txid().as_ref()))
            }
        }
    }

    /// Returns the signature hash of each Sapling spend of a V7 transaction, in order, and the
    /// one of its Sapling binding signature.
    ///
    /// Returns `None` if the transaction is not V7 or has no Sapling bundle.
    pub(crate) fn v7_sapling_sighashes(&self) -> Option<(Vec<SigHash>, SigHash)> {
        use zp_tx::sighash::V7SignatureContext::{SaplingBinding, SaplingSpend};

        let PrecomputedDigests::V7(v7) = &self.digests else {
            return None;
        };
        let spends = v7.tx.sapling_bundle()?.shielded_spends().len();
        self.v7_sighashes(spends, |index| SaplingSpend { index }, SaplingBinding)
    }

    /// Returns the signature hash of each Orchard action of a V7 transaction, in order, and
    /// the one of its Orchard binding signature.
    ///
    /// Returns `None` if the transaction is not V7 or has no Orchard bundle.
    pub(crate) fn v7_orchard_sighashes(&self) -> Option<(Vec<SigHash>, SigHash)> {
        use zp_tx::sighash::V7SignatureContext::{OrchardAction, OrchardBinding};

        let PrecomputedDigests::V7(v7) = &self.digests else {
            return None;
        };
        let actions = v7.tx.orchard_bundle()?.actions().len();
        self.v7_sighashes(actions, |index| OrchardAction { index }, OrchardBinding)
    }

    /// Returns the signature hash of each Ironwood action of a V7 transaction, in order, and
    /// the one of its Ironwood binding signature.
    ///
    /// Returns `None` if the transaction is not V7 or has no Ironwood bundle.
    pub(crate) fn v7_ironwood_sighashes(&self) -> Option<(Vec<SigHash>, SigHash)> {
        use zp_tx::sighash::V7SignatureContext::{IronwoodAction, IronwoodBinding};

        let PrecomputedDigests::V7(v7) = &self.digests else {
            return None;
        };
        let actions = v7.tx.ironwood_bundle()?.actions().len();
        self.v7_sighashes(actions, |index| IronwoodAction { index }, IronwoodBinding)
    }

    /// Returns the signature hash that the signatures of post-quantum (PQ) input `index` of a V7
    /// transaction sign: the message of each Bonsai signature ([ZIP 273]).
    ///
    /// Returns `None` if the transaction is not V7 or has no PQ input `index`.
    ///
    /// [ZIP 273]: https://zips.z.cash/zip-0273#signed-message
    pub(crate) fn v7_pq_input_sighash(&self, index: usize) -> Option<SigHash> {
        let PrecomputedDigests::V7(v7) = &self.digests else {
            return None;
        };
        // `zcash_primitives` has no signature hash for a PQ input that the transaction does not
        // have.
        if v7
            .tx
            .transparent_bundle()
            .is_none_or(|bundle| index >= bundle.pq_inputs().len())
        {
            return None;
        }

        let sighash = v7
            .sighash_data
            .signature_hash(&zp_tx::sighash::V7SignatureContext::Pq { index })
            .expect(
                "the transaction has PQ input `index`, and `new` checked that it has a spent PQ \
                 coin for each PQ input",
            );
        Some(SigHash(*sighash.as_ref()))
    }

    /// Returns the signature hashes of the first `count` positions of a bundle of a V7
    /// transaction, and the one of its binding signature.
    ///
    /// `count` must be the number of spends or actions of the bundle that the contexts name,
    /// in this transaction. Returns `None` if the transaction is not V7.
    ///
    /// # Panics
    ///
    /// If `count` is more than the bundle has.
    fn v7_sighashes(
        &self,
        count: usize,
        position: impl Fn(usize) -> zp_tx::sighash::V7SignatureContext,
        binding: zp_tx::sighash::V7SignatureContext,
    ) -> Option<(Vec<SigHash>, SigHash)> {
        let PrecomputedDigests::V7(v7) = &self.digests else {
            return None;
        };

        let sighash = |context| {
            let sighash = v7
                .sighash_data
                .signature_hash(&context)
                .expect("the bundle has this position");
            SigHash(*sighash.as_ref())
        };

        Some((
            (0..count).map(position).map(sighash).collect(),
            sighash(binding),
        ))
    }
}

/// Internal error type returned by [`sighash_inner`] when a sighash request
/// violates one of the documented preconditions of [`sighash`] or
/// [`sighash_v4_raw`].
///
/// Public callers (`SigHasher::sighash`, `SigHasher::sighash_v4_raw`) document
/// these conditions as panics, so they unwrap the result at the public
/// boundary. Keeping the internal code `Result`-shaped avoids spreading
/// `.expect()` calls across multiple locations whose justifications all
/// depend on the same caller invariants.
#[derive(Debug)]
pub(crate) enum SighashError {
    /// Caller passed an `input_index` greater than or equal to the number of
    /// transparent inputs the caller declared in `all_previous_outputs`.
    InputIndexOutOfBounds {
        input_index: usize,
        input_count: usize,
    },
    /// Caller asked for a transparent sighash on a transaction that
    /// `zcash_primitives` parsed without a transparent bundle. This contradicts
    /// the precondition that `Some((input_index, _))` is only passed for
    /// transactions with at least one transparent input.
    NoTransparentBundle,
    /// `input_index` is within bounds for `all_previous_outputs` but out of
    /// bounds for the transparent bundle's `vin` returned by
    /// `zcash_primitives`. Reaching this branch indicates a serialize /
    /// deserialize round-trip inconsistency between Zebra's `Transaction` and
    /// the parsed `zcash_primitives::Transaction`, which would be a bug in
    /// either crate.
    BundleInputCountMismatch {
        input_index: usize,
        bundle_vin_len: usize,
        all_prev_outputs_len: usize,
    },
    /// The previous output's value could not be converted to `Zatoshis`.
    /// Reaching this branch means the caller passed an output whose amount
    /// was not validated by the consensus rules before sighash computation.
    InvalidPreviousOutputAmount,
    /// `zcash_primitives` has no signature hash for the request. Callers reject the hash types
    /// that it refuses, and only sign inputs of V4 and later transactions.
    Library(zp_tx::sighash::SighashError),
    /// Caller asked for the signature hash that the shielded signatures of a transaction share,
    /// but a V7 transaction has none: each of its signatures has its own hash.
    NoSharedSighashInV7,
}

impl std::fmt::Display for SighashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InputIndexOutOfBounds {
                input_index,
                input_count,
            } => write!(
                f,
                "input_index {input_index} is out of bounds (transaction has \
                 {input_count} transparent inputs)"
            ),
            Self::NoTransparentBundle => f.write_str(
                "transparent sighash requested for a transaction with no \
                 transparent bundle (vin and vout both empty)",
            ),
            Self::BundleInputCountMismatch {
                input_index,
                bundle_vin_len,
                all_prev_outputs_len,
            } => write!(
                f,
                "input_index {input_index} valid for all_previous_outputs (len \
                 {all_prev_outputs_len}) but out of bounds for the parsed \
                 transparent bundle (vin len {bundle_vin_len}); this indicates \
                 a serialize/deserialize round-trip inconsistency"
            ),
            Self::InvalidPreviousOutputAmount => f.write_str(
                "previous output amount could not be converted to Zatoshis; \
                 the amount should have been validated before sighash \
                 computation",
            ),
            Self::Library(error) => write!(f, "no signature hash: {error}"),
            Self::NoSharedSighashInV7 => f.write_str(
                "shared shielded sighash requested for a V7 transaction, where \
                 each signature has its own sighash",
            ),
        }
    }
}

impl std::error::Error for SighashError {}

/// Compute a signature hash using librustzcash.
///
/// # Inputs
///
/// - `precomputed_tx_data`: precomputed data for the transaction whose
///   signature hash is being computed.
/// - `hash_type`: the type of hash (SIGHASH) being used.
/// - `input_index_script_code`: a tuple with the index of the transparent Input
///   for which we are producing a sighash and the respective script code being
///   validated, or None if it's a shielded input.
///
/// # Panics
///
/// - if `input_index_script_code` is `Some((input_index, _))` and `input_index`
///   is out of bounds for `precomputed_tx_data.all_previous_outputs`. The
///   public callers in `zebra-chain` document this as a precondition.
/// - if the previous output at `input_index` has a value that cannot be
///   converted to `Zatoshis`. Output values are validated before sighash
///   computation, so this branch is unreachable in practice.
/// - if `input_index_script_code` is `None` and the transaction is V7. Each
///   shielded signature of a V7 transaction has its own hash, returned by
///   `PrecomputedTxData::v7_sapling_sighashes` and its Orchard and Ironwood
///   equivalents.
pub(crate) fn sighash(
    precomputed_tx_data: &PrecomputedTxData,
    hash_type: HashType,
    input_index_script_code: Option<(usize, Vec<u8>)>,
) -> SigHash {
    sighash_inner(
        precomputed_tx_data,
        hash_type.try_into().expect("hash type should be canonical"),
        input_index_script_code,
    )
    .expect(
        "sighash precondition violated: callers must pass an in-bounds \
         input_index when computing a transparent sighash, and the transaction \
         must contain the transparent input being signed",
    )
}

/// Compute a pre-V5 (V4) signature hash using the raw `hash_type` byte.
///
/// `zcashd` serializes the full raw byte into the V4 sighash preimage and only
/// masks with `SIGHASH_MASK` (0x1f) for selection logic. Callers handling V5+
/// transactions must use [`sighash`] instead so ZIP-244 strictness is enforced.
///
/// # Panics
///
/// Same preconditions as [`sighash`].
pub(crate) fn sighash_v4_raw(
    precomputed_tx_data: &PrecomputedTxData,
    raw_hash_type: u8,
    input_index_script_code: Option<(usize, Vec<u8>)>,
) -> SigHash {
    sighash_inner(
        precomputed_tx_data,
        zcash_transparent::sighash::SighashType::from_raw(raw_hash_type),
        input_index_script_code,
    )
    .expect(
        "sighash precondition violated: callers must pass an in-bounds \
         input_index when computing a transparent sighash, and the transaction \
         must contain the transparent input being signed",
    )
}

/// Internal sighash computation that surfaces precondition violations through
/// `Result` instead of spreading `.expect()` calls across multiple sites.
///
/// All callers in `zebra-chain` unwrap the returned `Result` at the public
/// boundary, but funnelling the error variants through one type makes it
/// obvious which preconditions each call site relies on.
pub(crate) fn sighash_inner(
    precomputed_tx_data: &PrecomputedTxData,
    sighash_type: zcash_transparent::sighash::SighashType,
    input_index_script_code: Option<(usize, Vec<u8>)>,
) -> Result<SigHash, SighashError> {
    let sighash_data = match &precomputed_tx_data.digests {
        PrecomputedDigests::PreV7(sighash_data) => sighash_data,
        PrecomputedDigests::V7(v7) => {
            // A V7 transaction gets the ZIP 248 hash of the input, which ignores the script
            // code and only exists for `SIGHASH_ALL`. Callers check the hash type.
            let Some((input_index, _script_code)) = input_index_script_code else {
                return Err(SighashError::NoSharedSighashInV7);
            };
            let input_count = precomputed_tx_data.all_previous_outputs.len();
            if input_index >= input_count {
                return Err(SighashError::InputIndexOutOfBounds {
                    input_index,
                    input_count,
                });
            }

            return v7
                .sighash_data
                .signature_hash(&zp_tx::sighash::V7SignatureContext::Transparent {
                    index: input_index,
                })
                .map(|sighash| SigHash(*sighash.as_ref()))
                .map_err(SighashError::Library);
        }
    };

    let lock_script: zcash_transparent::address::Script;
    let unlock_script: zcash_transparent::address::Script;
    let signable_input = match input_index_script_code {
        Some((input_index, script_code)) => {
            // The `all_previous_outputs` vector is supplied by the caller in
            // 1:1 correspondence with `tx.inputs()`, and the transparent
            // bundle was produced by round-tripping the same transaction
            // bytes through `zcash_primitives::Transaction::read`. Both have
            // length equal to `tx.inputs().len()`, so an out-of-bounds index
            // is a caller error that should be reported once here.
            let all_prev_outputs_len = precomputed_tx_data.all_previous_outputs.len();
            let output = precomputed_tx_data
                .all_previous_outputs
                .get(input_index)
                .ok_or(SighashError::InputIndexOutOfBounds {
                    input_index,
                    input_count: all_prev_outputs_len,
                })?;
            // `zcash_primitives::Transaction::read` returns
            // `transparent_bundle = None` only when both `vin` and `vout` are
            // empty. The caller only reaches this branch with `Some(_)` when
            // the transaction has at least one transparent input, so reaching
            // a `None` here means the caller violated the precondition or
            // librustzcash changed its behaviour.
            let bundle = sighash_data
                .tx()
                .transparent_bundle()
                .ok_or(SighashError::NoTransparentBundle)?;
            lock_script = output.lock_script.clone().into();
            unlock_script = zcash_transparent::address::Script(script::Code(script_code));
            let value = output
                .value
                .try_into()
                .map_err(|_| SighashError::InvalidPreviousOutputAmount)?;
            let from_parts = zcash_transparent::sighash::SignableInput::from_parts(
                bundle,
                sighash_type,
                input_index,
                &unlock_script,
                &lock_script,
                value,
            )
            .map_err(|_| SighashError::BundleInputCountMismatch {
                input_index,
                bundle_vin_len: bundle.vin().len(),
                all_prev_outputs_len,
            })?;
            zp_tx::sighash::SignableInput::Transparent(from_parts)
        }
        None => zp_tx::sighash::SignableInput::Shielded,
    };

    sighash_data
        .signature_hash(&signable_input)
        .map(|sighash| SigHash(*sighash.as_ref()))
        .map_err(SighashError::Library)
}
