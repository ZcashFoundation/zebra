//! Signature hashes for Zcash transactions

use std::sync::Arc;

use zcash_protocol::value::ZatBalance;
use zcash_transparent::sighash::SighashType;

use super::Transaction;

use crate::parameters::{NetworkKind, NetworkUpgrade};
use crate::{transparent, Error};

use crate::primitives::zcash_primitives::{sighash, sighash_v4_raw, PrecomputedTxData};

bitflags::bitflags! {
    /// The different SigHash types, as defined in <https://zips.z.cash/zip-0143>
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    pub struct HashType: u32 {
        /// Sign all the outputs
        const ALL = 0b0000_0001;
        /// Sign none of the outputs - anyone can spend
        const NONE = 0b0000_0010;
        /// Sign one of the outputs - anyone can spend the rest
        const SINGLE = Self::ALL.bits() | Self::NONE.bits();
        /// Anyone can add inputs to this transaction
        const ANYONECANPAY = 0b1000_0000;

        /// Sign all the outputs and Anyone can add inputs to this transaction
        const ALL_ANYONECANPAY = Self::ALL.bits() | Self::ANYONECANPAY.bits();
        /// Sign none of the outputs and Anyone can add inputs to this transaction
        const NONE_ANYONECANPAY = Self::NONE.bits() | Self::ANYONECANPAY.bits();
        /// Sign one of the outputs and Anyone can add inputs to this transaction
        const SINGLE_ANYONECANPAY = Self::SINGLE.bits() | Self::ANYONECANPAY.bits();
    }
}

impl TryFrom<HashType> for SighashType {
    type Error = ();

    fn try_from(hash_type: HashType) -> Result<Self, Self::Error> {
        Ok(match hash_type {
            HashType::ALL => Self::ALL,
            HashType::NONE => Self::NONE,
            HashType::SINGLE => Self::SINGLE,
            HashType::ALL_ANYONECANPAY => Self::ALL_ANYONECANPAY,
            HashType::NONE_ANYONECANPAY => Self::NONE_ANYONECANPAY,
            HashType::SINGLE_ANYONECANPAY => Self::SINGLE_ANYONECANPAY,
            _other => return Err(()),
        })
    }
}

/// A Signature Hash (or SIGHASH) as specified in
/// <https://zips.z.cash/protocol/protocol.pdf#sighash>
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct SigHash(pub [u8; 32]);

impl AsRef<[u8; 32]> for SigHash {
    fn as_ref(&self) -> &[u8; 32] {
        &self.0
    }
}

impl AsRef<[u8]> for SigHash {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl From<SigHash> for [u8; 32] {
    fn from(sighash: SigHash) -> Self {
        sighash.0
    }
}

/// A SigHasher context which stores precomputed data that is reused
/// between sighash computations for the same transaction.
#[derive(Debug)]
pub struct SigHasher {
    precomputed_tx_data: PrecomputedTxData,
}

impl SigHasher {
    /// Create a new SigHasher for the given transaction.
    ///
    /// `all_previous_outputs` holds the output that each transparent input spends, in input
    /// order. `pq_spent_outputs` holds the outpoint and post-quantum (PQ) coin that each PQ input
    /// spends, in PQ input order. Every V7 signature hash, of a transparent input, a PQ input or
    /// a shielded signature, commits to the PQ coins ([ZIP 248]). Returns an error if an outpoint
    /// isn't the one its PQ input names, so a coin can't sign for another input.
    ///
    /// Returns an error if `nu` doesn't match the transaction's consensus branch ID or has none,
    /// or if a V5 or later transaction isn't given one previous output for each transparent input
    /// and one PQ coin for each PQ input.
    ///
    /// [ZIP 248]: https://zips.z.cash/zip-0248#s-4b-pq_spent_outputs_digest
    pub fn new(
        trans: &Transaction,
        nu: NetworkUpgrade,
        all_previous_outputs: Arc<Vec<transparent::Output>>,
        pq_spent_outputs: Arc<Vec<(transparent::OutPoint, transparent::PqOutput)>>,
    ) -> Result<Self, Error> {
        Ok(SigHasher {
            precomputed_tx_data: PrecomputedTxData::new(
                trans,
                nu,
                all_previous_outputs,
                pq_spent_outputs,
            )?,
        })
    }

    /// Calculate the sighash for the current transaction.
    ///
    /// # Details
    ///
    /// The `input_index_script_code` tuple indicates the index of the
    /// transparent Input for which we are producing a sighash and the
    /// respective script code being validated, or None if it's a shielded
    /// input.
    ///
    /// The sighash of a transparent input of a V7 transaction does not depend on `hash_type`
    /// or on the script code ([ZIP 248]), so the caller must check that the signature has the
    /// `SIGHASH_ALL` hash type.
    ///
    /// [ZIP 248]: https://zips.z.cash/zip-0248#variant-0-signature-digest
    ///
    /// # Panics
    ///
    /// - if the input index is out of bounds for self.inputs()
    /// - if `input_index_script_code` is `None` and the transaction is V7: each shielded
    ///   signature of a V7 transaction has its own sighash, see
    ///   `SigHasher::v7_sapling_sighashes` and its Orchard and Ironwood equivalents
    pub fn sighash(
        &self,
        hash_type: HashType,
        input_index_script_code: Option<(usize, Vec<u8>)>,
    ) -> SigHash {
        sighash(
            &self.precomputed_tx_data,
            hash_type,
            input_index_script_code,
        )
    }

    /// Calculate the sighash for the current pre-V5 (V4) transaction using the
    /// raw `hash_type` byte taken directly from the signature.
    ///
    /// This preserves non-canonical bits (e.g. `0x41`) in the preimage so that
    /// the resulting digest matches `zcashd`'s pre-V5 sighash semantics.
    /// Callers handling V5+ transactions must use [`SigHasher::sighash`].
    pub fn sighash_v4_raw(
        &self,
        raw_hash_type: u8,
        input_index_script_code: Option<(usize, Vec<u8>)>,
    ) -> SigHash {
        sighash_v4_raw(
            &self.precomputed_tx_data,
            raw_hash_type,
            input_index_script_code,
        )
    }

    /// Returns the Orchard bundle in the precomputed transaction data.
    pub fn orchard_bundle(
        &self,
    ) -> Option<::orchard::bundle::Bundle<::orchard::bundle::Authorized, ZatBalance>> {
        self.precomputed_tx_data.orchard_bundle()
    }

    /// Returns the Ironwood bundle in the precomputed transaction data (NU6.3 onward).
    pub fn ironwood_bundle(
        &self,
    ) -> Option<::orchard::bundle::Bundle<::orchard::bundle::Authorized, ZatBalance>> {
        self.precomputed_tx_data.ironwood_bundle()
    }

    /// Returns the Sapling bundle in the precomputed transaction data.
    pub fn sapling_bundle(
        &self,
    ) -> Option<sapling_crypto::Bundle<sapling_crypto::bundle::Authorized, ZatBalance>> {
        self.precomputed_tx_data.sapling_bundle()
    }

    /// Returns the sighash that the signatures of post-quantum (PQ) input `index` of a V7
    /// transaction sign ([ZIP 248]).
    ///
    /// Returns `None` if the transaction is not V7 or has no PQ input `index`.
    ///
    /// [ZIP 248]: https://zips.z.cash/zip-0248#variant-0-signature-digest
    pub fn v7_pq_input_sighash(&self, index: usize) -> Option<SigHash> {
        self.precomputed_tx_data.v7_pq_input_sighash(index)
    }

    /// Returns the message that the signatures of post-quantum (PQ) input `index` of a V7
    /// transaction sign on a network of `network` kind.
    ///
    /// The message is the length of the signing context as one byte, the signing context, then
    /// the [`Self::v7_pq_input_sighash`] of the input. The signing context is `ZCASH/PQ/OUT/`,
    /// the network name (`main`, `test` or `regtest`), then the format byte and the scheme byte
    /// of the PQ coin that the input spends. Signatures for one network or lock kind are not
    /// valid for another.
    ///
    /// Returns `None` if the transaction is not V7 or has no PQ input `index`.
    pub fn pq_signed_message(&self, network: NetworkKind, index: usize) -> Option<Vec<u8>> {
        self.precomputed_tx_data.pq_signed_message(network, index)
    }

    /// Returns the sighash of each Sapling spend of a V7 transaction, in the order of the
    /// spends, and the sighash of its Sapling binding signature ([ZIP 248]).
    ///
    /// Returns `None` if the transaction is not V7 or has no Sapling bundle.
    ///
    /// [ZIP 248]: https://zips.z.cash/zip-0248#variant-0-signature-digest
    pub fn v7_sapling_sighashes(&self) -> Option<(Vec<SigHash>, SigHash)> {
        self.precomputed_tx_data.v7_sapling_sighashes()
    }

    /// Returns the sighash of each Orchard action of a V7 transaction, in the order of the
    /// actions, and the sighash of its Orchard binding signature ([ZIP 248]).
    ///
    /// Returns `None` if the transaction is not V7 or has no Orchard bundle.
    ///
    /// [ZIP 248]: https://zips.z.cash/zip-0248#variant-0-signature-digest
    pub fn v7_orchard_sighashes(&self) -> Option<(Vec<SigHash>, SigHash)> {
        self.precomputed_tx_data.v7_orchard_sighashes()
    }

    /// Returns the sighash of each Ironwood action of a V7 transaction, in the order of the
    /// actions, and the sighash of its Ironwood binding signature ([ZIP 248]).
    ///
    /// Returns `None` if the transaction is not V7 or has no Ironwood bundle.
    ///
    /// [ZIP 248]: https://zips.z.cash/zip-0248#variant-0-signature-digest
    pub fn v7_ironwood_sighashes(&self) -> Option<(Vec<SigHash>, SigHash)> {
        self.precomputed_tx_data.v7_ironwood_sighashes()
    }
}
