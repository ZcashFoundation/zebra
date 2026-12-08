//! Signing transparent-only transactions in tests.
//!
//! Regtest tests use this to put real, signed, spendable transactions into block templates and
//! blocks.

use secp256k1::{Message, PublicKey, SecretKey};
use zcash_primitives::transaction::{
    builder::default_tx_expiry_delta,
    fees::{
        transparent::InputSize,
        zip317::{FeeRule, P2PKH_STANDARD_OUTPUT_SIZE},
        FeeRule as _,
    },
    sighash::{PrecomputedSighashData, SignableInput},
    Authorization, Authorized, TransactionData, TxVersion, Unauthorized,
};
use zcash_protocol::{
    consensus::{BlockHeight, BranchId},
    value::Zatoshis,
};
use zcash_transparent::{
    address::TransparentAddress,
    builder::{TransparentBuilder, TransparentSigningSet},
    bundle::OutPoint,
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

impl Transaction {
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
        Self::signed_transparent_with_version(network, target_height, key, inputs, outputs, None)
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
        )
    }

    /// Builds and signs the transaction of [`Transaction::signed_transparent`] with the given
    /// version, or with the version that `zcash_primitives` suggests for `target_height`.
    fn signed_transparent_with_version(
        network: &Network,
        target_height: Height,
        key: &TransparentSigningKey,
        inputs: &[(transparent::OutPoint, transparent::Output)],
        outputs: &[(transparent::Address, Amount<NonNegative>)],
        version: Option<TxVersion>,
    ) -> Result<Self, BoxError> {
        let target_height = compat::height_to_block_height(target_height);

        // The change output counts towards the fee, so it is always added below.
        let fee = FeeRule::standard()
            .fee_required(
                network,
                target_height,
                inputs.iter().map(|_| InputSize::STANDARD_P2PKH),
                std::iter::repeat_n(P2PKH_STANDARD_OUTPUT_SIZE, outputs.len() + 1),
                0,
                0,
                0,
                0,
            )
            .map_err(|err| format!("{err:?}"))?;

        let input_total: i64 = inputs
            .iter()
            .map(|(_, output)| output.value().zatoshis())
            .sum();
        let output_total: i64 = outputs.iter().map(|(_, value)| value.zatoshis()).sum();
        let change = input_total - output_total - i64::try_from(u64::from(fee))?;
        if change <= 0 {
            return Err(format!(
                "inputs ({input_total}) must exceed outputs ({output_total}) plus fee ({fee:?})"
            )
            .into());
        }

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

        let change_output = (key.address(network.kind()), Amount::try_from(change)?);
        // The mempool rejects dust outputs as non-standard.
        if transparent::Output::new(change_output.1, change_output.0.script()).is_dust() {
            return Err(format!("change ({change}) would be a dust output").into());
        }
        for (address, value) in outputs.iter().chain(std::iter::once(&change_output)) {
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

        let unauthed_tx =
            transparent_only::<Unauthorized>(version, branch_id, expiry_height, bundle, fee)?;
        let sighash_data = PrecomputedSighashData::new(unauthed_tx, &())?;
        let signed_bundle = sighash_data
            .tx()
            .transparent_bundle()
            .expect("bundle was just added")
            .clone()
            .apply_signatures(
                |input| {
                    *sighash_data
                        .signature_hash(&SignableInput::transparent(version, input))
                        .as_ref()
                },
                &signing_set,
            )?;

        let signed_tx =
            transparent_only::<Authorized>(version, branch_id, expiry_height, signed_bundle, fee)?
                .freeze()?;

        Ok(Self(signed_tx))
    }
}

/// Returns the data of a transaction that has only a transparent bundle and no lock time.
///
/// A V7 transaction states how much value leaves the transparent pool, which is `fee`, the
/// value of the spent outputs that `bundle` does not send to its outputs.
fn transparent_only<A: Authorization>(
    version: TxVersion,
    branch_id: BranchId,
    expiry_height: BlockHeight,
    bundle: zcash_transparent::bundle::Bundle<A::TransparentAuth, Zatoshis>,
    fee: Zatoshis,
) -> Result<TransactionData<A>, BoxError> {
    if version == TxVersion::V7 {
        return Ok(TransactionData::from_parts_v7_balanced(
            branch_id,
            0,
            expiry_height,
            fee.into(),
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
    ))
}
