//! Signing transparent-only transactions and building V7 coinbase transactions in tests.
//!
//! Regtest tests use this to put real, signed, spendable transactions into block templates and
//! blocks.

use rand::{rand_core::UnwrapErr, rngs::SysRng};
use sapling_crypto::prover::mock::{MockOutputProver, MockSpendProver};
use secp256k1::{Message, PublicKey, SecretKey};
use zcash_primitives::transaction::{
    builder::default_tx_expiry_delta,
    fees::{
        transparent::InputSize,
        zip317::{FeeRule, P2PKH_STANDARD_OUTPUT_SIZE},
        FeeRule as _,
    },
    sighash::{PrecomputedSighashData, SignableInput, V7SighashData, V7SignatureContext},
    Authorization, Authorized, TransactionData, TxVersion, Unauthorized,
};
use zcash_primitives::transaction::{
    builder::{BuildConfig, Builder, V7CoinbaseConfig},
    zip248::{CoinbaseBundle, LockboxId, ValuePoolDeltas},
};
use zcash_protocol::memo::MemoBytes;
use zcash_protocol::{
    consensus::{BlockHeight, BranchId},
    value::Zatoshis,
};
use zcash_transparent::bundle::{Bundle, TxOut};
use zcash_transparent::{
    address::TransparentAddress,
    builder::{NoPqKeys, TransparentBuilder, TransparentSigningSet},
    bundle::OutPoint,
    sighash::SignableTransparentInput,
};

use crate::{
    amount::{Amount, NonNegative},
    block::Height,
    parameters::{Network, NetworkKind},
    transaction::{compat, HashType, SigHasher, Transaction},
    transparent, BoxError,
};

/// A secp256k1 key that owns pay-to-public-key-hash outputs.
#[derive(Clone, Debug)]
pub struct TransparentSigningKey {
    secret: SecretKey,
    public: PublicKey,
}

impl TransparentSigningKey {
    /// Generates a random key.
    pub fn random() -> Self {
        let secret = loop {
            if let Ok(secret) = SecretKey::from_secret_bytes(rand::random()) {
                break secret;
            }
        };
        let public = PublicKey::from_secret_key(&secret);

        Self { secret, public }
    }

    /// Returns the key whose secret is `bytes`, or `None` if they aren't a valid secp256k1
    /// secret key.
    ///
    /// For tests and seed generators that must produce the same transactions on every run.
    pub fn from_secret_bytes(bytes: [u8; 32]) -> Option<Self> {
        let secret = SecretKey::from_secret_bytes(bytes).ok()?;
        let public = PublicKey::from_secret_key(&secret);

        Some(Self { secret, public })
    }

    /// Returns the pay-to-public-key-hash address of this key.
    pub fn address(&self, network_kind: NetworkKind) -> transparent::Address {
        match TransparentAddress::from_pubkey(&self.public) {
            TransparentAddress::PublicKeyHash(hash) => {
                transparent::Address::from_pub_key_hash(network_kind, hash)
            }
            _ => unreachable!("a public key always hashes to a P2PKH address"),
        }
    }

    /// Returns the unlock script of legacy input `index` of the transaction that `sighasher`
    /// hashes, which spends `spent_output`, a pay-to-public-key-hash output of this key: a
    /// `SIGHASH_ALL` signature of this key, then its public key.
    ///
    /// Use it for transactions that [`Transaction::signed_transparent`] can't build, such as
    /// V7 transactions with post-quantum inputs.
    ///
    /// # Panics
    ///
    /// If the transaction has no legacy input `index`.
    pub fn p2pkh_unlock_script(
        &self,
        sighasher: &SigHasher,
        index: usize,
        spent_output: &transparent::Output,
    ) -> transparent::Script {
        let sighash = sighasher.sighash(
            HashType::ALL,
            Some((index, spent_output.lock_script.as_raw_bytes().to_vec())),
        );
        let mut signature = self
            .secret
            .sign_ecdsa(Message::from_digest(sighash.0))
            .serialize_der()
            .to_vec();
        signature.push(u8::try_from(HashType::ALL.bits()).expect("hash types fit in a byte"));
        let public_key = self.public.serialize();

        let mut script = Vec::new();
        for push in [&signature[..], &public_key[..]] {
            script.push(u8::try_from(push.len()).expect("signatures and keys are short pushes"));
            script.extend_from_slice(push);
        }

        transparent::Script::new(&script)
    }
}

/// What a V7 coinbase transaction ([ZIP 248]) states and pays, for [`Transaction::v7_coinbase`].
///
/// The stated values are not checked against the block rules of a network, so a test can state
/// a wrong subsidy, deposit or fee total. But `zcash_primitives` only builds a coinbase
/// transaction whose outputs pay exactly [`V7Coinbase::payout`].
///
/// [ZIP 248]: https://zips.z.cash/zip-0248
#[derive(Clone, Debug, Default)]
pub struct V7Coinbase {
    /// The block height that the coinbase bundle states, which is also the expiry height.
    pub height: Height,

    /// The block subsidy that the coinbase bundle states.
    pub block_subsidy: Amount<NonNegative>,

    /// The lockbox deposits that the coinbase bundle states, as a lockbox identifier and a
    /// value, in ascending order of identifier.
    pub lockbox_deposits: Vec<(u64, Amount<NonNegative>)>,

    /// The miner's data in the coinbase bundle.
    pub miner_data: Vec<u8>,

    /// The total fees of the other transactions in the block, which the fee entry of the value
    /// pool deltas states.
    pub transaction_fees: Amount<NonNegative>,

    /// The transparent outputs, in order.
    pub transparent_outputs: Vec<(transparent::Address, Amount<NonNegative>)>,

    /// The Ironwood outputs, in order.
    pub ironwood_outputs: Vec<(::orchard::Address, Amount<NonNegative>)>,

    /// The Sapling outputs, in order, which get a mock proof. [ZIP 219] forbids them from NU8,
    /// so only a coinbase transaction that a test expects to be rejected has any.
    ///
    /// [ZIP 219]: https://zips.z.cash/zip-0219
    pub sapling_outputs: Vec<(sapling_crypto::PaymentAddress, Amount<NonNegative>)>,

    /// The outgoing viewing key that the shielded outputs are encrypted to. [ZIP 213] requires
    /// the all-zero key, which is the default.
    ///
    /// [ZIP 213]: https://zips.z.cash/zip-0213
    pub outgoing_viewing_key: [u8; 32],
}

impl V7Coinbase {
    /// Returns the coinbase bundle and the fees that `zcash_primitives` builds the transaction
    /// from.
    fn config(&self) -> Result<V7CoinbaseConfig, BoxError> {
        let lockbox_deposits = self
            .lockbox_deposits
            .iter()
            .map(|(id, value)| {
                Ok((
                    LockboxId::new(*id).ok_or("invalid lockbox ID")?,
                    zats(*value)?,
                ))
            })
            .collect::<Result<_, BoxError>>()?;
        let bundle = CoinbaseBundle::from_parts(
            compat::height_to_block_height(self.height),
            zats(self.block_subsidy)?,
            lockbox_deposits,
            self.miner_data.clone(),
            None,
        )
        .ok_or("the coinbase bundle fields are outside the ranges that ZIP 248 allows")?;

        Ok(V7CoinbaseConfig::new(bundle, zats(self.transaction_fees)?))
    }

    /// Returns the total value that the outputs have to pay: the stated subsidy less the stated
    /// lockbox deposits, plus the stated fees less the part of them that [ZIP 235] removes from
    /// circulation.
    ///
    /// [ZIP 235]: https://zips.z.cash/zip-0235
    pub fn payout(&self) -> Result<Amount<NonNegative>, BoxError> {
        let config = self.config()?;
        let fees = config.transaction_fees();
        let payout = (config.bundle().value_pool_delta(fees) + fees)
            .ok_or("the payout is outside the range of valid amounts")?;

        Ok(Amount::try_from(i64::from(payout))?)
    }

    /// Builds a transparent-only V7 coinbase transaction that also removes `zip233_amount`
    /// from circulation ([ZIP 233]).
    ///
    /// `zcash_primitives`'s `Builder::set_zip233_amount` is gated behind the `zip-233` feature
    /// and `zcash_unstable = "zip233"`, so this constructs the transaction directly from
    /// [`TransactionData::from_parts_with_value_pool_deltas`].
    ///
    /// [ZIP 233]: https://zips.z.cash/zip-0233
    pub fn build_transparent_with_zip233(
        &self,
        network: &Network,
        zip233_amount: Amount<NonNegative>,
    ) -> Result<Transaction, BoxError> {
        use zcash_primitives::transaction::zip248::{BundleId, BundleType, BundleVariant};
        use zcash_protocol::value::ZatBalance;

        let config = self.config()?;
        let height = compat::height_to_block_height(self.height);
        let fees = config.transaction_fees();
        let coinbase_delta = config.bundle().value_pool_delta(fees);
        let zip233_zats = zats(zip233_amount)?;

        let vout: Vec<TxOut<Zatoshis>> = self
            .transparent_outputs
            .iter()
            .map(|(address, value)| {
                compat::output_to_txout(&transparent::Output::new(*value, address.script()))
            })
            .collect();
        let transparent_total: i64 = vout
            .iter()
            .map(|output| i64::try_from(u64::from(output.value())))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .sum();
        let transparent_delta = ZatBalance::from_i64(-transparent_total)?;

        let transparent_bundle = (!vout.is_empty()).then(|| {
            Bundle::from_parts(
                Vec::new(),
                vout,
                Vec::new(),
                Vec::new(),
                zcash_transparent::bundle::Authorized,
            )
        });

        let deltas = ValuePoolDeltas::from_entries([
            (
                BundleId::new(BundleType::TRANSPARENT, BundleVariant::DEFAULT),
                transparent_delta,
            ),
            (
                BundleId::new(BundleType::COINBASE, BundleVariant::DEFAULT),
                coinbase_delta,
            ),
            (
                BundleId::new(BundleType::FEE, BundleVariant::DEFAULT),
                ZatBalance::from(fees),
            ),
            (
                BundleId::new(BundleType::ZIP233_NSM, BundleVariant::DEFAULT),
                -zip233_zats,
            ),
        ])?;

        let data = TransactionData::<Authorized>::from_parts_with_value_pool_deltas(
            TxVersion::V7,
            BranchId::for_height(network, height),
            0,
            height,
            deltas,
            transparent_bundle,
            None,
            None,
            None,
            None,
            Some(config.bundle().clone()),
            Default::default(),
        )?;

        Ok(Transaction(data.freeze()?))
    }
}

/// Converts a Zebra amount to the amount type of `zcash_protocol`.
fn zats(amount: Amount<NonNegative>) -> Result<Zatoshis, BoxError> {
    Ok(Zatoshis::from_u64(u64::from(amount))?)
}

impl Transaction {
    /// Builds the V7 coinbase transaction ([ZIP 248]) that `coinbase` describes, with
    /// `zcash_primitives`. NU8 must be active at its height on `network`.
    ///
    /// The transaction follows the V7 rules that need no chain state. It has no miner signals.
    /// An Ironwood output has a real proof and real signatures, and takes a few seconds to
    /// build. A Sapling output has a mock proof, which no verifier accepts.
    ///
    /// Returns an error for a coinbase transaction that `zcash_primitives` does not build: one
    /// whose outputs do not pay exactly [`V7Coinbase::payout`], that has no output, or that
    /// states an unassigned lockbox identifier, a zero or unordered lockbox deposit, deposits
    /// above the subsidy, a zero height, or more than 94 bytes of miner data.
    ///
    /// [ZIP 248]: https://zips.z.cash/zip-0248
    pub fn v7_coinbase(network: &Network, coinbase: &V7Coinbase) -> Result<Self, BoxError> {
        let mut builder = Builder::new(
            network,
            compat::height_to_block_height(coinbase.height),
            BuildConfig::V7Coinbase(coinbase.config()?),
        );

        for (address, value) in &coinbase.transparent_outputs {
            builder.add_transparent_output(&(*address).try_into()?, zats(*value)?)?;
        }
        for (address, value) in &coinbase.ironwood_outputs {
            builder
                .add_ironwood_output::<std::convert::Infallible>(
                    Some(coinbase.outgoing_viewing_key.into()),
                    *address,
                    zats(*value)?,
                    MemoBytes::empty(),
                )
                .map_err(|error| format!("{error:?}"))?;
        }
        for (address, value) in &coinbase.sapling_outputs {
            builder
                .add_sapling_output::<std::convert::Infallible>(
                    Some(sapling_crypto::keys::OutgoingViewingKey(
                        coinbase.outgoing_viewing_key,
                    )),
                    *address,
                    zats(*value)?,
                    MemoBytes::empty(),
                )
                .map_err(|error| format!("{error:?}"))?;
        }

        // A coinbase transaction has no Sapling spends, so only a Sapling output uses a mock
        // prover. The fee rule is unused: the coinbase configuration states the fees.
        let build_result = builder
            .build(
                &TransparentSigningSet::new(),
                &NoPqKeys,
                &[],
                &[],
                UnwrapErr(SysRng),
                &MockSpendProver,
                &MockOutputProver,
                &FeeRule::standard(),
            )
            .map_err(|error| format!("{error:?}"))?;

        Ok(Self(build_result.transaction().clone()))
    }

    /// Returns the smallest V7 coinbase transaction ([ZIP 248]) that follows the V7 rules which
    /// need no chain state, for a block at `height` that has no subsidy and no fees. NU8 must
    /// be active at `height` on `network`.
    ///
    /// It has no value pool deltas, no miner data, and one transparent output with no value
    /// and an empty script: a coinbase transaction needs an output. `zcash_primitives` only
    /// builds outputs that pay an address, so this transaction is made from its parts.
    ///
    /// [ZIP 248]: https://zips.z.cash/zip-0248
    pub fn smallest_v7_coinbase(network: &Network, height: Height) -> Result<Self, BoxError> {
        let height = compat::height_to_block_height(height);
        let output = TxOut::new(Zatoshis::ZERO, Default::default());
        let coinbase =
            CoinbaseBundle::from_parts(height, Zatoshis::ZERO, Vec::new(), Vec::new(), None)
                .ok_or("a coinbase bundle has a height above zero")?;

        let data = TransactionData::<Authorized>::from_parts_with_value_pool_deltas(
            TxVersion::V7,
            BranchId::for_height(network, height),
            0,
            height,
            ValuePoolDeltas::empty(),
            Some(Bundle::from_legacy_parts(
                Vec::new(),
                vec![output],
                zcash_transparent::bundle::Authorized,
            )),
            None,
            None,
            None,
            None,
            Some(coinbase),
            Default::default(),
        )?;
        data.check_v7_consensus_rules()
            .map_err(|error| format!("{error:?}"))?;

        Ok(Self(data.freeze()?))
    }

    /// Returns a V7 coinbase transaction ([ZIP 248]) for a block at `height` on `network`, whose
    /// outputs are the legacy outputs `outputs`, then the post-quantum (PQ) outputs `pq_outputs`.
    /// NU8 must be active at `height` on `network`.
    ///
    /// It states no subsidy, fees or value pool deltas, so it is well formed but doesn't balance
    /// against a block's subsidy. `zcash_primitives` doesn't build PQ outputs, so this
    /// transaction is made from its parts.
    ///
    /// [ZIP 248]: https://zips.z.cash/zip-0248
    pub fn test_v7_coinbase_with_pq_outputs(
        network: &Network,
        height: Height,
        outputs: Vec<transparent::Output>,
        pq_outputs: Vec<transparent::PqOutput>,
    ) -> Result<Self, BoxError> {
        let height = compat::height_to_block_height(height);
        let coinbase =
            CoinbaseBundle::from_parts(height, Zatoshis::ZERO, Vec::new(), Vec::new(), None)
                .ok_or("a coinbase bundle has a height above zero")?;
        let pq_outputs = pq_outputs
            .into_iter()
            .map(|output| output.try_into())
            .collect::<Result<_, transparent::UnsupportedPqFormat>>()?;

        let data = TransactionData::<Authorized>::from_parts_with_value_pool_deltas(
            TxVersion::V7,
            BranchId::for_height(network, height),
            0,
            height,
            ValuePoolDeltas::empty(),
            Some(Bundle::from_parts(
                Vec::new(),
                outputs.iter().map(compat::output_to_txout).collect(),
                Vec::new(),
                pq_outputs,
                zcash_transparent::bundle::Authorized,
            )),
            None,
            None,
            None,
            None,
            Some(coinbase),
            Default::default(),
        )?;

        Ok(Self(data.freeze()?))
    }

    /// Builds and signs a transparent-only transaction that spends `inputs`, which must all be
    /// P2PKH outputs owned by `key`, to `outputs`.
    ///
    /// Pays the ZIP-317 conventional fee and returns the remainder to `key` as a final change
    /// output, so `inputs` must cover `outputs` plus the fee with a non-dust amount left over.
    pub fn signed_transparent(
        network: &Network,
        target_height: Height,
        key: &TransparentSigningKey,
        inputs: &[(transparent::OutPoint, transparent::Output)],
        outputs: &[(transparent::Address, Amount<NonNegative>)],
    ) -> Result<Self, BoxError> {
        Self::signed_transparent_with_version(
            network,
            target_height,
            key,
            inputs,
            outputs,
            None,
            Amount::zero(),
        )
    }

    /// Builds and signs a V7 transaction ([ZIP 248]) like [`Transaction::signed_transparent`].
    /// NU8 must be active at `target_height`.
    ///
    /// [ZIP 248]: https://zips.z.cash/zip-0248
    pub fn signed_transparent_v7(
        network: &Network,
        target_height: Height,
        key: &TransparentSigningKey,
        inputs: &[(transparent::OutPoint, transparent::Output)],
        outputs: &[(transparent::Address, Amount<NonNegative>)],
    ) -> Result<Self, BoxError> {
        Self::signed_transparent_with_version(
            network,
            target_height,
            key,
            inputs,
            outputs,
            Some(TxVersion::V7),
            Amount::zero(),
        )
    }

    /// Builds and signs a V7 transaction ([ZIP 248]) that spends `inputs` to `outputs` and
    /// removes `zip233_amount` from circulation ([ZIP 233]). NU8 must be active at `target_height`.
    ///
    /// Pays the ZIP-317 conventional fee. When `inputs` leave value after `outputs`,
    /// `zip233_amount`, and the fee, sends the remainder back to `key` as a non-dust change
    /// output. When `inputs` equal `outputs + zip233_amount + fee` and either `outputs` or
    /// `zip233_amount` is non-empty/nonzero, omits the change output, allowing a removal-only
    /// transaction with zero transparent outputs.
    ///
    /// [ZIP 233]: https://zips.z.cash/zip-0233
    /// [ZIP 248]: https://zips.z.cash/zip-0248
    pub fn signed_transparent_v7_with_zip233(
        network: &Network,
        target_height: Height,
        key: &TransparentSigningKey,
        inputs: &[(transparent::OutPoint, transparent::Output)],
        outputs: &[(transparent::Address, Amount<NonNegative>)],
        zip233_amount: Amount<NonNegative>,
    ) -> Result<Self, BoxError> {
        Self::signed_transparent_with_version(
            network,
            target_height,
            key,
            inputs,
            outputs,
            Some(TxVersion::V7),
            zip233_amount,
        )
    }

    /// Builds and signs the transaction of [`Transaction::signed_transparent`] with the given
    /// version (or with the version that `zcash_primitives` suggests for `target_height`) and
    /// ZIP 233 removal amount.
    fn signed_transparent_with_version(
        network: &Network,
        target_height: Height,
        key: &TransparentSigningKey,
        inputs: &[(transparent::OutPoint, transparent::Output)],
        outputs: &[(transparent::Address, Amount<NonNegative>)],
        version: Option<TxVersion>,
        zip233_amount: Amount<NonNegative>,
    ) -> Result<Self, BoxError> {
        let target_height = compat::height_to_block_height(target_height);

        let fee_for = |output_count: usize| -> Result<Zatoshis, BoxError> {
            FeeRule::standard()
                .fee_required(
                    network,
                    target_height,
                    inputs.iter().map(|_| InputSize::STANDARD_P2PKH),
                    std::iter::repeat_n(P2PKH_STANDARD_OUTPUT_SIZE, output_count),
                    0,
                    0,
                    0,
                    0,
                )
                .map_err(|err| format!("{err:?}").into())
        };

        let input_total: i64 = inputs
            .iter()
            .map(|(_, output)| output.value().zatoshis())
            .sum();
        let output_total: i64 = outputs.iter().map(|(_, value)| value.zatoshis()).sum();
        let zip233_zats = zip233_amount.zatoshis();
        let zip233_zatoshis = zats(zip233_amount)?;

        // Check whether inputs match outputs + zip233_amount + fee with no change output
        // (e.g. a ZIP 233 removal-only transaction with zero transparent outputs).
        let fee_without_change = fee_for(outputs.len())?;
        let exact_without_change = (!outputs.is_empty() || !zip233_amount.is_zero())
            && input_total - output_total - zip233_zats
                == i64::try_from(u64::from(fee_without_change))?;

        let (fee, change_output) = if exact_without_change {
            (fee_without_change, None)
        } else {
            // The change output counts towards the fee, so compute the fee for outputs.len() + 1.
            let fee = fee_for(outputs.len() + 1)?;
            let change = input_total - output_total - zip233_zats - i64::try_from(u64::from(fee))?;
            if change <= 0 {
                return Err(format!(
                    "inputs ({input_total}) must exceed outputs ({output_total}) plus zip233 ({zip233_zats}) plus fee ({fee:?})"
                )
                .into());
            }
            let change_output = (key.address(network.kind()), Amount::try_from(change)?);
            // The mempool rejects dust outputs as non-standard.
            if transparent::Output::new(change_output.1, change_output.0.script()).is_dust() {
                return Err(format!("change ({change}) would be a dust output").into());
            }
            (fee, Some(change_output))
        };

        let mut signing_set = TransparentSigningSet::new();
        let pubkey = signing_set.add_key(key.secret);

        let mut builder = TransparentBuilder::empty();
        for (outpoint, output) in inputs {
            builder.add_p2pkh_input(
                pubkey,
                OutPoint::new(outpoint.hash.0, outpoint.index),
                compat::output_to_txout(output),
            )?;
        }

        for (address, value) in outputs.iter().chain(change_output.iter()) {
            builder.add_output(
                &(*address).try_into()?,
                Zatoshis::from_u64(u64::from(*value))?,
            )?;
        }
        let bundle = builder
            .build()
            .ok_or("transaction has no transparent inputs or outputs")?;

        let branch_id = BranchId::for_height(network, target_height);
        let version = version.unwrap_or_else(|| TxVersion::suggested_for_branch(branch_id));
        let expiry_height = target_height + default_tx_expiry_delta(branch_id);

        let unauthed_tx = transparent_only::<Unauthorized>(
            version,
            branch_id,
            expiry_height,
            bundle,
            inputs,
            fee,
            zip233_zatoshis,
        )?;
        // A V7 transaction signs the ZIP 248 hash of each input, and earlier versions sign the
        // ZIP 143 or ZIP 244 hash.
        let signed_bundle = if version == TxVersion::V7 {
            let sighash_data = V7SighashData::from_authorizing_context(&unauthed_tx, &())?;
            unauthed_tx
                .transparent_bundle()
                .expect("bundle was just added")
                .clone()
                .apply_signatures(
                    |input| {
                        let context = match input {
                            SignableTransparentInput::Legacy(input) => {
                                V7SignatureContext::Transparent {
                                    index: *input.index(),
                                }
                            }
                            SignableTransparentInput::Pq(input) => V7SignatureContext::Pq {
                                index: *input.index(),
                            },
                        };
                        *sighash_data
                            .signature_hash(&context)
                            .expect("the input is from this transaction")
                            .as_ref()
                    },
                    &signing_set,
                    &NoPqKeys,
                )?
        } else {
            let sighash_data = PrecomputedSighashData::new(unauthed_tx, &())?;
            sighash_data
                .tx()
                .transparent_bundle()
                .expect("bundle was just added")
                .clone()
                .apply_signatures(
                    |input| match input {
                        SignableTransparentInput::Legacy(input) => *sighash_data
                            .signature_hash(&SignableInput::Transparent(input))
                            .expect("the input is from this transaction")
                            .as_ref(),
                        SignableTransparentInput::Pq(_) => {
                            unreachable!("only a V7 transaction has PQ inputs")
                        }
                    },
                    &signing_set,
                    &NoPqKeys,
                )?
        };

        let signed_tx = transparent_only::<Authorized>(
            version,
            branch_id,
            expiry_height,
            signed_bundle,
            inputs,
            fee,
            zip233_zatoshis,
        )?
        .freeze()?;

        Ok(Self(signed_tx))
    }
}

/// Returns the data of a transaction that has only a transparent bundle and no lock time.
///
/// A V7 transaction states how much value leaves the transparent pool, which is `fee + zip233_amount`,
/// the value of the `spent` outputs that `bundle` does not send to its outputs.
fn transparent_only<A: Authorization>(
    version: TxVersion,
    branch_id: BranchId,
    expiry_height: BlockHeight,
    bundle: zcash_transparent::bundle::Bundle<A::TransparentAuth, Zatoshis>,
    spent: &[(transparent::OutPoint, transparent::Output)],
    fee: Zatoshis,
    zip233_amount: Zatoshis,
) -> Result<TransactionData<A>, BoxError> {
    if version == TxVersion::V7 {
        let transparent_balance =
            (fee + zip233_amount).ok_or("fee + zip233_amount overflowed Zatoshis")?;
        return Ok(TransactionData::from_parts_v7_balanced(
            branch_id,
            0,
            expiry_height,
            transparent_balance.into(),
            |prevout| {
                let (_, output) = spent.iter().find(|(outpoint, _)| {
                    (&outpoint.hash.0, outpoint.index) == (prevout.hash(), prevout.n())
                })?;
                Zatoshis::from_u64(output.value().into()).ok()
            },
            zip233_amount,
            Some(bundle),
            None,
            None,
            None,
        )?);
    }
    Ok(TransactionData::from_parts(
        version,
        branch_id,
        0,
        expiry_height,
        Some(bundle),
        None,
        None,
        None,
    )?)
}
