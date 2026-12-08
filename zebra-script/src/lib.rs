//! Zebra transparent script verification with the Rust `zcash_script` interpreter.
#![doc(html_favicon_url = "https://zfnd.org/wp-content/uploads/2022/03/zebra-favicon-128.png")]
#![doc(html_logo_url = "https://zfnd.org/wp-content/uploads/2022/03/zebra-icon.png")]
#![doc(html_root_url = "https://docs.rs/zebra_script")]
#![forbid(unsafe_code)]

#[cfg(test)]
mod tests;

use core::fmt;
use std::{io, num::NonZeroUsize, sync::Arc};

use thiserror::Error;

use zcash_script::{
    interpreter::{self, CallbackTransactionSignatureChecker, Flags},
    opcode::PossiblyBad,
    pq,
    script::{self, Evaluable as _},
    Opcode,
};
use zcash_transparent::bundle as zp_transparent;
use zebra_chain::{
    parameters::{ConsensusBranchId, NetworkUpgrade},
    serialization::{sha256d, CompactSizeMessage, ZcashSerialize},
    transaction::{HashType, SigHasher, UnminedTxId},
    transparent,
};

/// Errors from transaction preparation and script verification.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// script verification failed
    ScriptInvalid,
    /// input index out of bounds
    TxIndex,
    /// tx is a coinbase transaction and should not be verified
    TxCoinbase,
    /// tx is a pre-Overwinter transaction, and Zebra can't compute its signature hashes
    TxPreOverwinter,
    /// The interpreter rejected a script component.
    Interpreter {
        /// The component that failed.
        component: script::ComponentType,
        /// The interpreter error.
        #[source]
        error: script::Error,
    },
    /// transaction is invalid according to zebra_chain (not a zcash_script error)
    TxInvalid(#[from] zebra_chain::Error),
    /// a signature of a V7 transaction input does not have the `SIGHASH_ALL` hash type
    SighashTypeNotAll,
    /// the transaction spends post-quantum coins, but the caller did not supply them
    PqCoinsMissing,
    /// the spending script of a post-quantum input failed
    Pq(#[source] pq::Error),
    /// the body of a post-quantum input does not match the commitment of the coin that it spends
    PqCommitmentMismatch,
    /// the coin that a post-quantum input spends has a lock that no consensus rule defines
    PqLockUndefined,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&match self {
            Error::ScriptInvalid => "script verification failed".to_owned(),
            Error::TxIndex => "input index out of bounds".to_owned(),
            Error::TxCoinbase => {
                "tx is a coinbase transaction and should not be verified".to_owned()
            }
            Error::TxPreOverwinter => {
                "tx is a pre-Overwinter transaction, and Zebra can't compute its signature hashes"
                    .to_owned()
            }
            Error::Interpreter { component, error } => {
                format!("{component:?} script failed: {error}")
            }
            Error::TxInvalid(e) => format!("tx is invalid: {e}"),
            Error::SighashTypeNotAll => {
                "a signature of a V7 transaction input does not have the SIGHASH_ALL hash type"
                    .to_owned()
            }
            Error::PqCoinsMissing => {
                "the transaction spends post-quantum coins, but the caller did not supply them"
                    .to_owned()
            }
            Error::Pq(e) => format!("post-quantum input script failed: {e}"),
            Error::PqCommitmentMismatch => "the body of a post-quantum input does not match the \
                 commitment of the coin that it spends"
                .to_owned(),
            Error::PqLockUndefined => "the coin that a post-quantum input spends has a lock that \
                 no consensus rule defines"
                .to_owned(),
        })
    }
}

/// A preprocessed Transaction which can be used to verify scripts within said
/// Transaction.
#[derive(Debug)]
pub struct CachedFfiTransaction {
    /// The deserialized Zebra transaction.
    ///
    /// This field is private so that `transaction`, and `all_previous_outputs` always match.
    transaction: Arc<zebra_chain::transaction::Transaction>,

    /// The outputs from previous transactions that match each input in the transaction
    /// being verified.
    all_previous_outputs: Arc<Vec<transparent::Output>>,

    /// The outpoints and post-quantum (PQ) coins that the PQ inputs of the transaction spend, in
    /// PQ input order.
    pq_spent_outputs: Arc<Vec<(transparent::OutPoint, transparent::PqOutput)>>,

    /// The sighasher context to use to compute sighashes.
    sighasher: SigHasher,

    /// The commitment returned by [`Self::context_digest`], computed by [`Self::new`] when an
    /// input script can pass verification.
    context_digest: Option<[u8; 32]>,

    /// The commitment returned by [`Self::pq_context_digest`], computed by [`Self::new`] when
    /// a PQ input script can pass verification.
    pq_context_digest: Option<[u8; 32]>,
}

/// The kind of input that a verification context digest is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputKind {
    /// A legacy transparent input, which [`CachedFfiTransaction::is_valid`] verifies.
    Legacy = 0,
    /// A post-quantum (PQ) input, which [`CachedFfiTransaction::is_valid_pq`] verifies.
    Pq = 1,
}

impl CachedFfiTransaction {
    /// Construct a `CachedFfiTransaction` from a `Transaction`, the outputs from previous
    /// transactions that match each input in the transaction being verified, and the
    /// outpoints and post-quantum (PQ) coins that its PQ inputs spend.
    ///
    /// `all_previous_outputs` follows the order of the transparent inputs, and `pq_spent_outputs`
    /// the order of the PQ inputs. Returns an error if an outpoint isn't the one its PQ input
    /// names. Every V7 signature hash commits to the PQ coins, so the
    /// signatures of the transparent inputs depend on them too.
    pub fn new(
        transaction: Arc<zebra_chain::transaction::Transaction>,
        all_previous_outputs: Arc<Vec<transparent::Output>>,
        pq_spent_outputs: Arc<Vec<(transparent::OutPoint, transparent::PqOutput)>>,
        nu: NetworkUpgrade,
    ) -> Result<Self, Error> {
        let sighasher = SigHasher::new(
            &transaction,
            nu,
            all_previous_outputs.clone(),
            pq_spent_outputs.clone(),
        )?;
        // `SigHasher::new` has already rejected network upgrades without a consensus branch ID.
        let branch_id = nu
            .branch_id()
            .ok_or(zebra_chain::Error::InvalidConsensusBranchId)?;
        let mut cached = Self {
            transaction,
            all_previous_outputs,
            pq_spent_outputs,
            sighasher,
            context_digest: None,
            pq_context_digest: None,
        };

        // `is_valid` and `is_valid_pq` reject every input of a coinbase transaction, of a
        // pre-Overwinter transaction, or of a transaction whose spent outputs don't match its
        // inputs, so there is no success to commit to.
        let outputs_match = !cached.transaction.is_coinbase()
            && cached.transaction.is_overwintered()
            && cached.all_previous_outputs.len() == cached.vin().len()
            && cached.pq_spent_outputs.len() == cached.pq_vin().len()
            && cached
                .pq_vin()
                .iter()
                .zip(cached.pq_spent_outputs.iter())
                .all(|(input, (outpoint, _))| spends_outpoint(input, outpoint));
        if outputs_match && !cached.vin().is_empty() {
            cached.context_digest = cached.digest_context(branch_id, InputKind::Legacy);
        }
        if outputs_match && !cached.pq_vin().is_empty() {
            cached.pq_context_digest = cached.digest_context(branch_id, InputKind::Pq);
        }

        Ok(cached)
    }

    /// Construct a `CachedFfiTransaction` from a `Transaction` that spends no post-quantum (PQ)
    /// coins, and the outputs from previous transactions that match each input in the
    /// transaction being verified.
    ///
    /// Returns [`Error::PqCoinsMissing`] if the transaction has a PQ input. Use [`Self::new`] to
    /// supply the coins that its PQ inputs spend.
    pub fn new_legacy(
        transaction: Arc<zebra_chain::transaction::Transaction>,
        all_previous_outputs: Arc<Vec<transparent::Output>>,
        nu: NetworkUpgrade,
    ) -> Result<Self, Error> {
        if transaction
            .transparent_bundle()
            .is_some_and(|bundle| !bundle.pq_inputs().is_empty())
        {
            return Err(Error::PqCoinsMissing);
        }

        Self::new(transaction, all_previous_outputs, Arc::new(Vec::new()), nu)
    }

    /// Returns the transparent inputs of this transaction, borrowed from the underlying
    /// `zcash_primitives` transaction.
    fn vin(&self) -> &[zp_transparent::TxIn<zp_transparent::Authorized>] {
        self.transaction
            .transparent_bundle()
            .map(|bundle| bundle.vin())
            .unwrap_or_default()
    }

    /// Returns the post-quantum (PQ) inputs of this transaction, borrowed from the underlying
    /// `zcash_primitives` transaction.
    fn pq_vin(&self) -> &[zp_transparent::pq::Input<zp_transparent::Authorized>] {
        self.transaction
            .transparent_bundle()
            .map(|bundle| bundle.pq_inputs())
            .unwrap_or_default()
    }

    /// Returns the number of transparent outputs of this transaction, read from the underlying
    /// `zcash_primitives` transaction.
    ///
    /// `Transaction::outputs()` rebuilds and converts the whole output vector, which is far too
    /// expensive for the per-signature-check sighash callback.
    fn vout_len(&self) -> usize {
        self.transaction
            .transparent_bundle()
            .map_or(0, |bundle| bundle.vout().len())
    }

    /// Returns the outputs from previous transactions that match each input in the transaction
    /// being verified.
    pub fn all_previous_outputs(&self) -> &Vec<transparent::Output> {
        &self.all_previous_outputs
    }

    /// Return the sighasher being used for this transaction.
    pub fn sighasher(&self) -> &SigHasher {
        &self.sighasher
    }

    /// Returns a commitment to everything [`Self::is_valid`] reads except the input index.
    ///
    /// It commits to the transaction's [`UnminedTxId`], whose legacy hash or authorizing data
    /// digest covers every signature script, to the consensus branch ID that sighashes are
    /// computed under, to the number of spent outputs and each one's value and length-prefixed
    /// `scriptPubKey`, in input order, and to the number of spent post-quantum (PQ) coins and
    /// each one's value and lock, in PQ input order. A V7 sighash commits to the PQ coins. The
    /// script verification flags depend only on the transaction version, which the ID commits
    /// to. Callers can remember a successful [`Self::is_valid`] under this digest and the input
    /// index.
    ///
    /// [`Self::new`] computes the digest alongside the sighash precomputation, so this only copies
    /// it. It is `None` for coinbase transactions, pre-Overwinter transactions, transactions
    /// without transparent inputs, spent outputs that don't match the inputs one to one, and spent
    /// outputs too large to encode.
    pub fn context_digest(&self) -> Option<[u8; 32]> {
        self.context_digest
    }

    /// Returns a commitment to everything [`Self::is_valid_pq`] reads except the PQ input index.
    ///
    /// It commits to what [`Self::context_digest`] commits to, and to the input kind, so it never
    /// equals a
    /// [`Self::context_digest`]. Callers can remember a successful [`Self::is_valid_pq`] under
    /// this digest and the PQ input index.
    ///
    /// It is `None` for coinbase transactions, transactions without PQ inputs, spent outputs or
    /// PQ coins that don't match the inputs one to one, and spent outputs too large to encode.
    pub fn pq_context_digest(&self) -> Option<[u8; 32]> {
        self.pq_context_digest
    }

    /// Returns the digest of the verification context of an input of `kind`, with sighashes
    /// computed under `branch_id`, or `None` if the context is too large to encode.
    fn digest_context(&self, branch_id: ConsensusBranchId, kind: InputKind) -> Option<[u8; 32]> {
        let mut digest = sha256d::Writer::default();
        self.write_context(branch_id, kind, &mut digest).ok()?;
        Some(digest.finish())
    }

    /// Writes the verification context of an input of `kind`, which [`Self::context_digest`] or
    /// [`Self::pq_context_digest`] commits to, with sighashes computed under `branch_id`.
    ///
    /// Every field is fixed-size or length-prefixed, so different contexts never write the same
    /// bytes.
    fn write_context(
        &self,
        branch_id: ConsensusBranchId,
        kind: InputKind,
        mut writer: impl io::Write,
    ) -> io::Result<()> {
        writer.write_all(&[kind as u8])?;
        match self.transaction.unmined_id() {
            UnminedTxId::Legacy(id) => {
                writer.write_all(&[0])?;
                writer.write_all(&id.0)?;
            }
            UnminedTxId::Witnessed(id) => {
                writer.write_all(&[1])?;
                writer.write_all(&id.as_bytes())?;
            }
        }
        writer.write_all(&u32::from(branch_id).to_le_bytes())?;
        CompactSizeMessage::try_from(self.all_previous_outputs.len())?
            .zcash_serialize(&mut writer)?;
        for output in self.all_previous_outputs.iter() {
            output.zcash_serialize(&mut writer)?;
        }
        CompactSizeMessage::try_from(self.pq_spent_outputs.len())?.zcash_serialize(&mut writer)?;
        // The outpoints are the transaction's own: `SigHasher::new` refused any other.
        for (_outpoint, coin) in self.pq_spent_outputs.iter() {
            writer.write_all(&coin.value.zatoshis().to_le_bytes())?;
            writer.write_all(&coin.lock.lookup_key())?;
        }
        Ok(())
    }

    /// Returns the total number of P2SH sigops across all inputs of this transaction.
    ///
    /// Mirrors zcashd's [`GetP2SHSigOpCount()`].
    ///
    /// For each P2SH input (where the spent `scriptPubKey` is P2SH), the redeem script (the last
    /// data push in the `scriptSig`) is parsed in "accurate" mode and its sigops are counted.
    /// Coinbase inputs contribute zero.
    ///
    /// This must be included in the block-wide `MAX_BLOCK_SIGOPS` total to match zcashd's consensus
    /// behavior.
    ///
    /// The total also counts the signature checks of the post-quantum (PQ) inputs, see
    /// [`pq_sigop_count`].
    ///
    /// [`GetP2SHSigOpCount()`]: https://github.com/zcash/zcash/blob/v6.11.0/src/main.cpp#L840-L852
    pub fn p2sh_sigops(&self) -> u32 {
        p2sh_sigop_count(&self.transaction, &self.all_previous_outputs)
            .saturating_add(pq_sigop_count(&self.transaction, &self.pq_spent_outputs))
    }

    /// Verifies that post-quantum (PQ) input `pq_input_index` of the transaction spends the PQ
    /// coin that it refers to ([ZIP 248]).
    ///
    /// The unlock script of the input pushes arguments, then a body: the script that the coin's
    /// commitment commits to. The body runs on the arguments under the PQ script
    /// rules of `zcash_script`. Its checking opcodes verify Bonsai signatures of
    /// [`SigHasher::v7_pq_input_sighash`], with the context `ZcashT` ([ZIP 273]).
    ///
    /// Returns [`Error::PqCommitmentMismatch`] if the body does not match the coin,
    /// [`Error::ScriptInvalid`] if the body ends false, and [`Error::Pq`] for every other script
    /// failure, including a non-empty signature that isn't exactly one Bonsai signature long. A
    /// PQ signature has no hash type byte ([ZIP 273]).
    ///
    /// [ZIP 248]: https://zips.z.cash/zip-0248
    /// [ZIP 273]: https://zips.z.cash/zip-0273#signed-message
    pub fn is_valid_pq(&self, pq_input_index: usize) -> Result<(), Error> {
        if self.transaction.is_coinbase() {
            return Err(Error::TxCoinbase);
        }

        let input = self.pq_vin().get(pq_input_index).ok_or(Error::TxIndex)?;
        let (_, coin) = self
            .pq_spent_outputs
            .get(pq_input_index)
            .filter(|_| self.pq_spent_outputs.len() == self.pq_vin().len())
            .filter(|(outpoint, _)| spends_outpoint(input, outpoint))
            .ok_or(Error::TxIndex)?;
        let spend = authenticate_pq_spend(&input.script_sig().0 .0, &coin.lock)?;
        let sighash = self
            .sighasher
            .v7_pq_input_sighash(pq_input_index)
            .ok_or(Error::TxIndex)?;

        // A PQ signature has no hash type, and its message is the input's signature hash, so the
        // lock time checks never ask for a digest.
        let no_sighash = |_: &script::Code, _: &zcash_script::signature::HashType| None;
        let checker = PqSignatureChecker {
            message: &sighash.0,
            lock_time: CallbackTransactionSignatureChecker {
                sighash: &no_sighash,
                lock_time: i64::from(self.transaction.raw_lock_time()),
                is_final: input.sequence() == u32::MAX,
            },
        };
        match pq::eval_script(&spend, &coin.lock.commitment, BONSAI_SIZES, &checker) {
            Ok(true) => Ok(()),
            Ok(false) => Err(Error::ScriptInvalid),
            Err(error) => Err(Error::Pq(error)),
        }
    }

    /// Verify if the script in the input at `input_index` of a transaction correctly spends the
    /// matching [`transparent::Output`] it refers to.
    ///
    /// The input of a V7 transaction is also invalid, with [`Error::SighashTypeNotAll`], if
    /// its scripts give a signature check a signature that is not `SIGHASH_ALL`.
    ///
    /// Returns [`Error::TxPreOverwinter`] for the inputs of a pre-Overwinter transaction, which is
    /// one without the `fOverwintered` flag, such as a version 1 or 2 transaction. Zebra can't
    /// compute the signature hashes of those transactions, so it can't verify their scripts.
    #[allow(clippy::unwrap_in_result)]
    pub fn is_valid(&self, input_index: usize) -> Result<(), Error> {
        let previous_output = self
            .all_previous_outputs
            .get(input_index)
            .filter(|_| self.all_previous_outputs.len() == self.vin().len())
            .ok_or(Error::TxIndex)?
            .clone();

        let transparent::Output {
            value: _,
            lock_script,
        } = previous_output;
        let script_pub_key: &[u8] = lock_script.as_raw_bytes();

        let flags = Flags::P2SH | Flags::CHECKLOCKTIMEVERIFY;

        let lock_time = self.transaction.raw_lock_time();
        let txin = self.vin().get(input_index).ok_or(Error::TxIndex)?;
        let is_final = txin.sequence() == u32::MAX;

        if *txin.prevout() == zp_transparent::OutPoint::NULL {
            Err(Error::TxCoinbase)?;
        }

        // `zcash_primitives` panics when it is asked for the signature hash of a pre-Overwinter
        // transaction, so the sighash callback below must never run for one. The callback can't
        // return `None` for them instead: zcashd does compute these signature hashes, so failing
        // only the signature check would accept scripts that zcashd rejects, such as
        // `<pubkey> OP_CHECKSIG OP_NOT` with a valid signature.
        if !self.transaction.is_overwintered() {
            Err(Error::TxPreOverwinter)?;
        }

        let signature_script: &[u8] = &txin.script_sig().0 .0;

        let script =
            script::Raw::from_raw_parts(signature_script.to_vec(), script_pub_key.to_vec());

        // `Transaction::version` is also 7 for a pre-Overwinter transaction whose header says
        // 7, which is not a V7 transaction.
        let is_v7 = self.transaction.tx_version() == zcash_primitives::transaction::TxVersion::V7;

        // Returning `None` fails only this signature check, like zcashd's `CheckSig`: the
        // interpreter pushes false, which later opcodes such as `OP_NOT` may consume.
        let calculate_sighash =
            |script_code: &script::Code, hash_type: &zcash_script::signature::HashType| {
                // For v5+ transactions: reject undefined hash_type values,
                // matching zcashd's SighashType::parse behavior.
                // Valid values: {0x01, 0x02, 0x03, 0x81, 0x82, 0x83}.
                if self.transaction.version() >= 5 {
                    let valid_v5_types: &[i32] = &[0x01, 0x02, 0x03, 0x81, 0x82, 0x83];
                    if !valid_v5_types.contains(&hash_type.raw_bits()) {
                        return None;
                    }
                }

                // For v5+ transactions: reject SIGHASH_SINGLE when there is
                // no corresponding output (an output at the same index as
                // the input being verified). ZIP-244 §S.2a marks this as a
                // consensus failure; zcashd throws in `SignatureHash` and
                // `CheckSig` catches the exception to fail the script.
                if self.transaction.version() >= 5
                    && hash_type.signed_outputs() == zcash_script::signature::SignedOutputs::Single
                    && input_index >= self.vout_len()
                {
                    return None;
                }

                // V7 only has a sighash for `SIGHASH_ALL`. `Flags::SigHashAllOnly` already fails
                // the script for other types, but asking for their sighash would panic.
                if is_v7 && hash_type.raw_bits() != 0x01 {
                    return None;
                }

                let script_code_vec = script_code.0.clone();

                // For pre-v5 (v4) transactions: zcashd serializes the raw
                // hash_type byte into the sighash preimage (only masking with
                // 0x1f for selection logic). Use the raw byte to match.
                if self.transaction.version() < 5 {
                    let raw_byte = hash_type.raw_bits() as u8;
                    return Some(
                        self.sighasher()
                            .sighash_v4_raw(raw_byte, Some((input_index, script_code_vec)))
                            .0,
                    );
                }

                let mut our_hash_type = match hash_type.signed_outputs() {
                    zcash_script::signature::SignedOutputs::All => HashType::ALL,
                    zcash_script::signature::SignedOutputs::Single => HashType::SINGLE,
                    zcash_script::signature::SignedOutputs::None => HashType::NONE,
                };
                if hash_type.anyone_can_pay() {
                    our_hash_type |= HashType::ANYONECANPAY;
                }
                Some(
                    self.sighasher()
                        .sighash(our_hash_type, Some((input_index, script_code_vec)))
                        .0,
                )
            };
        let checker = CallbackTransactionSignatureChecker {
            sighash: &calculate_sighash,
            lock_time: i64::from(lock_time),
            is_final,
        };

        // # Consensus
        //
        // > the hash_type byte of every nonempty signature supplied to OP_CHECKSIG,
        // > OP_CHECKSIGVERIFY, OP_CHECKMULTISIG, or OP_CHECKMULTISIGVERIFY when validating that
        // > input MUST be SIGHASH_ALL (0x01).
        //
        // <https://zips.z.cash/zip-0248#bundle-local-rules>
        let flags = if is_v7 {
            flags | Flags::SigHashAllOnly
        } else {
            flags
        };

        match script.eval(flags, &checker) {
            Err((_, script::Error::Interpreter(_, interpreter::Error::SigHashNotAll))) => {
                Err(Error::SighashTypeNotAll)
            }
            Ok(true) => Ok(()),
            Ok(false) => Err(Error::ScriptInvalid),
            Err((component, error)) => Err(Error::Interpreter { component, error }),
        }
    }
}

/// The key and signature sizes of Bonsai, the signature scheme of every post-quantum (PQ) lock
/// that consensus rules define. The evaluator enforces them at every signature check, and
/// charges each check one signature's worth of the input script.
const BONSAI_SIZES: pq::SchemeSizes = pq::SchemeSizes {
    public_key_bytes: zpq_blake2_160::PUBLIC_KEY_BYTES,
    signature_bytes: match NonZeroUsize::new(zpq_blake2_160::SIGNATURE_BYTES) {
        Some(bytes) => bytes,
        None => panic!("a Bonsai signature is not empty"),
    },
};

// The PQ evaluator bounds each argument at the largest one that a defined scheme needs: a
// signature, which has no hash type byte. A scheme with larger signatures must raise that bound.
const _: () = assert!(pq::MAX_ARGUMENT_BYTES == zpq_blake2_160::SIGNATURE_BYTES);

/// Returns the spend of a coin locked by `lock` that `unlock_script` makes, if the body that it
/// reveals matches the commitment of the lock.
///
/// The scan only applies the cheap size and push rules, so an oversized script is rejected
/// before it is hashed.
fn authenticate_pq_spend<'a>(
    unlock_script: &'a [u8],
    lock: &transparent::PqLock,
) -> Result<pq::SpendingInput<'a>, Error> {
    // Bonsai in format 0 is the only lock that consensus rules define.
    if !lock.is_defined() {
        return Err(Error::PqLockUndefined);
    }
    let spend = pq::SpendingInput::scan(unlock_script).map_err(Error::Pq)?;
    if transparent::pq_commitment(spend.body()) != lock.commitment {
        return Err(Error::PqCommitmentMismatch);
    }

    Ok(spend)
}

/// Checks that the post-quantum (PQ) input with `unlock_script` reveals the body that `coin`
/// commits to, in an input script that is push-only and within the consensus size limits. It doesn't run the body
/// or check any signature.
///
/// Returns the signature checks of the input, like [`pq_input_sigop_count`], so a caller that
/// needs both scans the script and hashes its body once.
///
/// [`CachedFfiTransaction::is_valid_pq`] runs this check first, and returns the same error for
/// an input that fails it. The mempool runs it before the signature checks, so that an input that
/// can never be valid fails with a script error.
pub fn authenticate_pq_input(
    unlock_script: &[u8],
    coin: &transparent::PqOutput,
) -> Result<u32, Error> {
    authenticate_pq_spend(unlock_script, &coin.lock).map(|spend| spend.sigop_count(BONSAI_SIZES))
}

/// Checks the Bonsai signatures and the lock time of a post-quantum (PQ) input.
struct PqSignatureChecker<'a> {
    /// The message that every signature of the input signs: its signature hash.
    message: &'a [u8],
    /// The checker of the legacy lock time rules, which PQ inputs share.
    lock_time: CallbackTransactionSignatureChecker<'a>,
}

impl pq::SignatureChecker for PqSignatureChecker<'_> {
    fn check_signature(
        &self,
        signature: &[u8],
        public_key: &[u8],
    ) -> Result<bool, interpreter::Error> {
        // The evaluator decides an empty signature itself, and has checked the sizes of this
        // key and signature. A PQ signature has no hash type byte, and signs with the context
        // `ZcashT` on every network ([ZIP 273]).
        //
        // [ZIP 273]: https://zips.z.cash/zip-0273#signed-message
        Ok(zpq_blake2_160::verify(
            public_key,
            self.message,
            zcash_transparent::bundle::pq::SIGNING_CONTEXT,
            signature,
        ))
    }

    fn check_lock_time(&self, lock_time: i64) -> bool {
        interpreter::SignatureChecker::check_lock_time(&self.lock_time, lock_time)
    }
}

/// Returns the most signature checks that post-quantum (PQ) input `input` can run when it spends
/// `coin`: the checking opcodes of the body that it reveals, or what the length of its unlock
/// script pays for, whichever is fewer.
///
/// The legacy counter must not count a PQ input: it stops at the large pushes of the input,
/// and it reads the PQ checking opcodes as unknown opcodes. An input whose body does not match
/// the coin counts nothing here, and fails verification.
pub fn pq_input_sigop_count(input: &transparent::PqInput, coin: &transparent::PqOutput) -> u32 {
    pq_script_sigop_count(input.unlock_script.as_raw_bytes(), &coin.lock)
}

/// Returns the signature checks of the PQ input with `unlock_script` that spends a coin locked
/// by `lock`, see [`pq_input_sigop_count`].
fn pq_script_sigop_count(unlock_script: &[u8], lock: &transparent::PqLock) -> u32 {
    authenticate_pq_spend(unlock_script, lock).map_or(0, |spend| spend.sigop_count(BONSAI_SIZES))
}

/// Returns the signature checks of all post-quantum (PQ) inputs of `tx`, see
/// [`pq_input_sigop_count`].
///
/// `pq_spent_outputs` holds the outpoint and PQ coin that each PQ input spends, in PQ input
/// order. If it doesn't pair one coin with each PQ input, in order, or `tx` is a coinbase
/// transaction, this counts nothing, and verification rejects the transaction.
pub fn pq_sigop_count(
    tx: &zebra_chain::transaction::Transaction,
    pq_spent_outputs: &[(transparent::OutPoint, transparent::PqOutput)],
) -> u32 {
    let Some(bundle) = tx.transparent_bundle() else {
        return 0;
    };
    let inputs = bundle.pq_inputs();

    let paired = inputs.len() == pq_spent_outputs.len()
        && inputs
            .iter()
            .zip(pq_spent_outputs)
            .all(|(input, (outpoint, _))| spends_outpoint(input, outpoint));
    if tx.is_coinbase() || !paired {
        return 0;
    }

    inputs
        .iter()
        .zip(pq_spent_outputs)
        .map(|(input, (_, coin))| pq_script_sigop_count(&input.script_sig().0 .0, &coin.lock))
        .fold(0, u32::saturating_add)
}

/// Returns whether the PQ `input` spends `outpoint`.
fn spends_outpoint(
    input: &zp_transparent::pq::Input<zp_transparent::Authorized>,
    outpoint: &transparent::OutPoint,
) -> bool {
    input.prevout().hash() == &outpoint.hash.0 && input.prevout().n() == outpoint.index
}

/// Trait for counting the number of transparent signature operations in the transparent inputs and
/// outputs of a transaction.
///
/// Mirrors zcashd's [`GetLegacySigOpCount()`].
///
/// All transparent inputs are included, including the coinbase input script. zcashd charges
/// coinbase `scriptSig` sigops against the block `MAX_BLOCK_SIGOPS` limit, so Zebra must do the
/// same to avoid a consensus split.
///
/// [`GetLegacySigOpCount()`]: https://github.com/zcash/zcash/blob/v6.11.0/src/main.cpp#L826-L836
pub trait Sigops {
    /// Returns the number of transparent signature operations in the
    /// transparent inputs and outputs of the given transaction.
    fn sigops(&self) -> u32 {
        self.scripts()
            .iter()
            .map(|script| legacy_sigop_count(script))
            .sum()
    }

    /// Returns the input and output scripts in the transaction as owned byte vectors.
    ///
    /// For consensus sigop accounting, this must include the coinbase input
    /// script (height prefix followed by extra data), matching zcashd's
    /// `GetLegacySigOpCount()`.
    fn scripts(&self) -> Vec<Vec<u8>>;
}

impl Sigops for zebra_chain::transaction::Transaction {
    fn scripts(&self) -> Vec<Vec<u8>> {
        let mut scripts: Vec<Vec<u8>> = self
            .inputs()
            .into_iter()
            .map(|input| match &input {
                transparent::Input::PrevOut { unlock_script, .. } => {
                    unlock_script.as_raw_bytes().to_vec()
                }
                // Coinbase scriptSig = encoded height || extra data, which must be reconstructed
                // for sigop counting. `coinbase_script()` round-trips through
                // `write_coinbase_height`, which only fails when called on a malformed in-memory
                // genesis coinbase. Any coinbase that was successfully deserialized round-trips
                // cleanly, so this `expect` cannot fire on validation paths.
                transparent::Input::Coinbase { .. } => input
                    .coinbase_script()
                    .expect("coinbase_script reconstructs from a deserialized coinbase input"),
            })
            .collect();

        scripts.extend(
            self.outputs()
                .into_iter()
                .map(|o| o.lock_script.as_raw_bytes().to_vec()),
        );

        scripts
    }
}

impl Sigops for zebra_chain::transaction::UnminedTx {
    fn scripts(&self) -> Vec<Vec<u8>> {
        self.transaction.scripts()
    }
}

impl Sigops for CachedFfiTransaction {
    fn scripts(&self) -> Vec<Vec<u8>> {
        self.transaction.scripts()
    }
}

impl Sigops for zcash_primitives::transaction::Transaction {
    fn scripts(&self) -> Vec<Vec<u8>> {
        self.transparent_bundle()
            .into_iter()
            .flat_map(|bundle| {
                // `zcash_primitives` stores the coinbase input's full serialized scriptSig (height
                // prefix + extra data) in the synthesized input's script_sig, so it is included
                // as-is for sigop counting.
                bundle
                    .vin()
                    .iter()
                    .map(|i| i.script_sig().0 .0.clone())
                    .chain(bundle.vout().iter().map(|o| o.script_pubkey().0 .0.clone()))
            })
            .collect()
    }
}

/// Counts the signature operations in `script` like zcashd's `CScript::GetSigOpCount(false)`.
///
/// Output scripts can contain pushes larger than the 520-byte execution limit, because creating an
/// output never executes its script. zcashd keeps counting after such a push, and so does
/// `zcash_script` from version 0.6.1, which is why Zebra requires at least that version.
pub fn legacy_sigop_count(script: &[u8]) -> u32 {
    script::Code(script.to_vec()).sig_op_count(false)
}

/// Extract the redeem script bytes from a P2SH scriptSig.
///
/// Mirrors zcashd's P2SH redeem-script extraction in
/// [`CScript::GetSigOpCount(const CScript& scriptSig)`].
///
/// Iterates the scriptSig opcodes and returns the last successfully pushed data value. Returns
/// `None` if any opcode fails to parse, OR if any opcode is not a push value (zcashd: `opcode >
/// OP_16`). This matches zcashd's behavior of returning 0 P2SH sigops for malformed or
/// non-push-only scriptSigs.
///
/// [`CScript::GetSigOpCount(const CScript& scriptSig)`]: https://github.com/zcash/zcash/blob/v6.11.0/src/script/script.cpp#L176-L199
fn extract_p2sh_redeem_script(unlock_script: &transparent::Script) -> Option<Vec<u8>> {
    let code = script::Code(unlock_script.as_raw_bytes().to_vec());
    let mut last_push_data: Option<Vec<u8>> = None;
    for opcode in code.parse() {
        match opcode {
            Ok(PossiblyBad::Good(Opcode::PushValue(pv))) => {
                last_push_data = Some(pv.value());
            }
            // Non-push opcode (operation, control, or bad) or parse error: zcashd returns 0 sigops
            // in this case. Match that behavior by discarding any data collected so far.
            _ => return None,
        }
    }
    last_push_data
}

/// Returns the P2SH sigop count for a single input.
///
/// `spent_output` must be the output spent by `input`.
///
/// Returns 0 for non-P2SH inputs, coinbase inputs, and P2SH inputs where no redeem script can be
/// extracted from the scriptSig (mirroring zcashd's `CScript::GetSigOpCount(scriptSig)`, which
/// returns 0 when the scriptSig is not push-only).
///
/// This is the per-input counting used by [`p2sh_sigop_count`] for the block-wide consensus sigop
/// total, and by the mempool standardness gate that rejects high-sigop P2SH inputs before script
/// verification.
pub fn p2sh_input_sigop_count(
    input: &transparent::Input,
    spent_output: &transparent::Output,
) -> u32 {
    let unlock_script = match input {
        transparent::Input::PrevOut { unlock_script, .. } => unlock_script,
        transparent::Input::Coinbase { .. } => return 0,
    };

    let lock_code = script::Code(spent_output.lock_script.as_raw_bytes().to_vec());

    if !lock_code.is_pay_to_script_hash() {
        return 0;
    }

    let Some(redeemed_bytes) = extract_p2sh_redeem_script(unlock_script) else {
        return 0;
    };

    // Count the redeem script's sigops in zcashd's "accurate" mode, matching
    // `GetP2SHSigOpCount` -> `CScript::GetSigOpCount(scriptSig)` -> `subscript.GetSigOpCount(true)`.
    // The redeem script is at most 520 bytes, so `zcash_script`'s execution push limit cannot stop
    // this count early. Disabled opcodes, including OP_CODESEPARATOR, do not stop it either.
    script::Code(redeemed_bytes).sig_op_count(true)
}

/// Returns the total number of P2SH sigops across all inputs of `tx`.
///
/// Mirrors zcashd's [`GetP2SHSigOpCount()`].
///
/// Coinbase transactions always return zero, matching zcashd's early-return for `tx.IsCoinBase()`.
/// Callers are therefore permitted to pass an empty `spent_outputs` slice for coinbase transactions
/// (which is what the block-verifier does, since coinbase inputs have no previous output).
///
/// # Correctness
///
/// For non-coinbase transactions, `spent_outputs.len()` must equal the number of transparent inputs
/// in `tx`. If the lengths differ, `zip()` silently truncates the longer iterator, causing an
/// incorrect (undercount) result.
///
/// [`GetP2SHSigOpCount()`]: https://github.com/zcash/zcash/blob/v6.11.0/src/main.cpp#L840-L852
pub fn p2sh_sigop_count(
    tx: &zebra_chain::transaction::Transaction,
    spent_outputs: &[transparent::Output],
) -> u32 {
    if tx.is_coinbase() {
        return 0;
    }

    debug_assert_eq!(
        tx.inputs().len(),
        spent_outputs.len(),
        "spent_outputs must align with transaction inputs for non-coinbase txs"
    );

    tx.inputs()
        .iter()
        .zip(spent_outputs.iter())
        .map(|(input, spent_output)| p2sh_input_sigop_count(input, spent_output))
        .sum()
}
