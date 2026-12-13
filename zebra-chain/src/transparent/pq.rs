//! Post-quantum (PQ) transparent outputs and inputs, which a V7 transparent bundle carries after
//! its legacy ones.
//!
//! A PQ output is not a script. It is a value and a lock: a format, a signature scheme within that
//! format, and a 32-byte commitment to the script that may spend it. A typed entry makes any code
//! that ignores PQ data fail closed, where a script-shaped output would fail open wherever a node
//! missed the PQ check.
//!
//! PQ coins live in the same UTXO set as legacy coins. PQ output `j` of transaction `T` has the
//! outpoint `(T, n + j)`, where `n` is the number of legacy outputs of `T`. Each coin records its
//! kind, so that a legacy input only spends a legacy coin, and a PQ input only a PQ coin.
//!
//! These types convert from and to the `zcash_transparent` types that the transaction holds.

use zcash_protocol::value::Zatoshis;
use zcash_transparent::bundle::pq;

use crate::{
    amount::{Amount, NonNegative},
    transaction,
    transparent::{OutPoint, Script, ONE_THIRD_DUST_THRESHOLD_RATE},
};

/// The length of a PQ output's commitment.
pub const PQ_COMMITMENT_LEN: usize = pq::COMMITMENT_BYTES;

/// The BLAKE2b personalization of a format 0 commitment, from ZIP 273.
const FORMAT_ZERO_PERSONALIZATION: &[u8; 16] = b"ZcashIP273Script";

/// Returns the format 0 commitment to `body`, the script that a PQ input reveals: its
/// BLAKE2b-256 hash with personalization `ZcashIP273Script`.
pub fn pq_commitment(body: &[u8]) -> [u8; PQ_COMMITMENT_LEN] {
    blake2b_simd::Params::new()
        .hash_length(PQ_COMMITMENT_LEN)
        .personal(FORMAT_ZERO_PERSONALIZATION)
        .hash(body)
        .as_bytes()
        .try_into()
        .expect("the hash has the commitment's length")
}

/// The length of a PQ lookup key: a format byte, a scheme byte, and the commitment.
pub const PQ_LOOKUP_KEY_BYTES: usize = 1 + 1 + PQ_COMMITMENT_LEN;

/// The format byte of a PQ output, which says how its commitment is computed and which rules
/// spend it.
///
/// It holds any byte, so that a lookup key or a stored coin can name a format that no rules
/// define. [`PqLock::is_defined`] says whether a format and scheme pair is defined.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PqFormat(u8);

impl PqFormat {
    /// Format 0: the commitment is the BLAKE2b-256 hash of the spending script, with
    /// personalization `ZcashIP273Script`.
    pub const ZERO: Self = Self(pq::Format::V0.to_byte());

    /// Returns the format that `byte` encodes.
    pub const fn from_u8(byte: u8) -> Self {
        Self(byte)
    }

    /// Returns the format's byte.
    pub const fn to_u8(self) -> u8 {
        self.0
    }
}

/// The signature scheme byte of a PQ output, within its format.
///
/// It holds any byte, so that a lookup key or a stored coin can name a scheme that no rules
/// define. [`PqLock::is_defined`] says whether a format and scheme pair is defined.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PqScheme(u8);

impl PqScheme {
    /// Bonsai, the only scheme that format 0 defines.
    pub const BONSAI: Self = Self(pq::Scheme::BONSAI.to_byte());

    /// Returns the scheme that `byte` encodes.
    pub const fn from_u8(byte: u8) -> Self {
        Self(byte)
    }

    /// Returns the scheme's byte.
    pub const fn to_u8(self) -> u8 {
        self.0
    }
}

/// What a PQ coin is locked to: the format and scheme of its output, and the commitment to the
/// script that may spend it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PqLock {
    /// How the commitment is computed, and which rules spend the coin.
    pub format: PqFormat,
    /// The signature scheme within `format`.
    pub scheme: PqScheme,
    /// The commitment to the script that may spend the coin.
    pub commitment: [u8; PQ_COMMITMENT_LEN],
}

impl PqLock {
    /// Returns the key that the node and wallets look this lock up by: its format, its scheme,
    /// then its commitment.
    pub fn lookup_key(&self) -> [u8; PQ_LOOKUP_KEY_BYTES] {
        let mut key = [0; PQ_LOOKUP_KEY_BYTES];
        key[0] = self.format.to_u8();
        key[1] = self.scheme.to_u8();
        key[2..].copy_from_slice(&self.commitment);
        key
    }

    /// Returns the lock that `key` names, or `None` if consensus rules do not define its format
    /// and scheme pair.
    pub fn from_lookup_key(key: &[u8; PQ_LOOKUP_KEY_BYTES]) -> Option<Self> {
        let [format, scheme, commitment @ ..] = key;
        let lock = Self {
            format: PqFormat::from_u8(*format),
            scheme: PqScheme::from_u8(*scheme),
            commitment: *commitment,
        };

        lock.is_defined().then_some(lock)
    }

    /// Returns `true` if consensus rules define this lock's format and scheme pair. Bonsai in
    /// format 0 is the only one.
    pub fn is_defined(&self) -> bool {
        self.format == PqFormat::ZERO && self.scheme == PqScheme::BONSAI
    }
}

/// A PQ output of a V7 transparent bundle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PqOutput {
    /// The output's value.
    pub value: Amount<NonNegative>,
    /// What the output is locked to.
    pub lock: PqLock,
}

impl PqOutput {
    /// The size of an encoded PQ output: an 8-byte value, a format byte, a scheme byte, and the
    /// commitment.
    pub const SERIALIZED_SIZE: u32 = 8 + PQ_LOOKUP_KEY_BYTES as u32;

    /// Returns a new [`PqOutput`].
    pub fn new(value: Amount<NonNegative>, lock: PqLock) -> Self {
        Self { value, lock }
    }

    /// Returns the output's value.
    pub fn value(&self) -> Amount<NonNegative> {
        self.value
    }

    /// Returns `true` if the output is dust: worth less than relaying and spending it costs.
    ///
    /// This is the rule of [`super::Output::is_dust`], applied to this output's encoded size,
    /// which puts the threshold at 57 zatoshis. It is a mempool policy, not a consensus rule.
    pub fn is_dust(&self) -> bool {
        let threshold = 3 * (ONE_THIRD_DUST_THRESHOLD_RATE * (Self::SERIALIZED_SIZE + 148) / 1000);
        self.value.zatoshis() < i64::from(threshold)
    }
}

impl From<&pq::Output<Zatoshis>> for PqOutput {
    fn from(output: &pq::Output<Zatoshis>) -> Self {
        Self {
            value: Amount::try_from(u64::from(output.value()))
                .expect("a `Zatoshis` value is always a valid non-negative `Amount`"),
            lock: PqLock {
                // The library type only holds format 0 outputs.
                format: PqFormat::ZERO,
                scheme: PqScheme::from_u8(output.scheme().to_byte()),
                commitment: *output.commitment().as_bytes(),
            },
        }
    }
}

/// A PQ output's format is one that transactions can't encode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("transactions can't encode PQ output format {}", .0.to_u8())]
pub struct UnsupportedPqFormat(pub PqFormat);

impl TryFrom<PqOutput> for pq::Output<Zatoshis> {
    type Error = UnsupportedPqFormat;

    /// Converts a PQ output to the library type, which only holds format 0 outputs. It keeps an
    /// undefined scheme, which transaction consensus rules reject.
    // The value conversion can't fail: an `Amount<NonNegative>` is always a valid `Zatoshis`.
    #[allow(clippy::unwrap_in_result)]
    fn try_from(output: PqOutput) -> Result<Self, Self::Error> {
        if output.lock.format != PqFormat::ZERO {
            return Err(UnsupportedPqFormat(output.lock.format));
        }

        Ok(pq::Output::new(
            Zatoshis::from_nonnegative_i64(output.value.into())
                .expect("an `Amount<NonNegative>` is always a valid `Zatoshis` value"),
            pq::Scheme::from_byte(output.lock.scheme.to_u8()),
            pq::Commitment::from_bytes(output.lock.commitment),
        ))
    }
}

/// A PQ input of a V7 transparent bundle: the PQ coin it spends, its sequence number, and its
/// input script.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PqInput {
    /// The PQ coin this input spends.
    pub outpoint: OutPoint,
    /// The input's sequence number.
    pub sequence: u32,
    /// The input's script: the arguments of the spend, then the script that the spent coin's
    /// commitment commits to.
    pub unlock_script: Script,
}

impl From<&pq::Input<zcash_transparent::bundle::Authorized>> for PqInput {
    fn from(input: &pq::Input<zcash_transparent::bundle::Authorized>) -> Self {
        Self {
            outpoint: OutPoint {
                hash: transaction::Hash(*input.prevout().hash()),
                index: input.prevout().n(),
            },
            sequence: input.sequence(),
            unlock_script: Script::new(&input.script_sig().0 .0),
        }
    }
}

impl TryFrom<&PqInput> for pq::Input<zcash_transparent::bundle::Authorized> {
    type Error = pq::Error;

    /// Converts a PQ input to the library type, which never spends the null outpoint.
    fn try_from(input: &PqInput) -> Result<Self, Self::Error> {
        pq::Input::new(
            zcash_transparent::bundle::OutPoint::new(input.outpoint.hash.0, input.outpoint.index),
            zcash_transparent::address::Script(zcash_script::script::Code(
                input.unlock_script.as_raw_bytes().to_vec(),
            )),
            input.sequence,
        )
    }
}

#[cfg(any(test, feature = "proptest-impl"))]
impl serde::Serialize for PqLock {
    /// Serializes the lock as the hex encoding of its lookup key.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&hex::encode(self.lookup_key()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Bonsai lock with every commitment byte set to `byte`.
    fn bonsai(byte: u8) -> PqLock {
        PqLock {
            format: PqFormat::ZERO,
            scheme: PqScheme::BONSAI,
            commitment: [byte; PQ_COMMITMENT_LEN],
        }
    }

    /// The commitment in the worked example of ZIP 273, to a body that checks one Bonsai key.
    #[test]
    fn commitment_matches_the_zip_example() {
        let body = hex::decode(
            "28c7dafd90b356690c2fc2e5f89bbe5174172acde077a719deace0852d8a65eec1bbb72d4c40759d07ba",
        )
        .expect("valid hex");

        assert_eq!(
            hex::encode(pq_commitment(&body)),
            "40ea1dc25507b3479d9b268a47f3fd5b69abab599f6291780fb799d9ea5f1303"
        );
    }

    #[test]
    fn pq_outputs_below_57_zatoshis_are_dust() {
        let output = |value: i64| PqOutput::new(value.try_into().expect("valid"), bonsai(0));

        assert!(output(56).is_dust());
        assert!(!output(57).is_dust());
    }

    #[test]
    fn lookup_keys_are_the_format_and_scheme_then_the_commitment() {
        let lock = bonsai(7);
        let key = lock.lookup_key();

        assert_eq!(key[..2], [0, 1]);
        assert_eq!(key[2..], [7; PQ_COMMITMENT_LEN]);
        assert_eq!(PqLock::from_lookup_key(&key), Some(lock));
    }

    #[test]
    fn only_the_defined_format_and_scheme_pair_names_a_lock() {
        let mut defined = Vec::new();
        for format in 0..=u8::MAX {
            for scheme in 0..=u8::MAX {
                let mut key = [0; PQ_LOOKUP_KEY_BYTES];
                key[0] = format;
                key[1] = scheme;
                if PqLock::from_lookup_key(&key).is_some() {
                    defined.push((format, scheme));
                }
            }
        }

        assert_eq!(defined, [(0, 1)], "only format 0 with Bonsai is defined");
    }

    #[test]
    fn pq_entries_convert_to_and_from_the_library_types() {
        let output = PqOutput::new(1234.try_into().expect("valid"), bonsai(9));
        let library = pq::Output::<Zatoshis>::try_from(output).expect("a defined lock");
        assert_eq!(PqOutput::from(&library), output);

        // The library type keeps an undefined scheme for consensus rules to reject, but it
        // can't hold another format.
        let undefined_scheme = PqOutput::new(
            1234.try_into().expect("valid"),
            PqLock {
                scheme: PqScheme::from_u8(2),
                ..bonsai(9)
            },
        );
        let library = pq::Output::<Zatoshis>::try_from(undefined_scheme).expect("format 0");
        assert_eq!(PqOutput::from(&library), undefined_scheme);

        let other_format = PqLock {
            format: PqFormat::from_u8(1),
            ..bonsai(9)
        };
        assert_eq!(
            pq::Output::<Zatoshis>::try_from(PqOutput::new(
                1234.try_into().expect("valid"),
                other_format
            )),
            Err(UnsupportedPqFormat(PqFormat::from_u8(1)))
        );

        let input = PqInput {
            outpoint: OutPoint {
                hash: transaction::Hash([3; 32]),
                index: 5,
            },
            sequence: 6,
            unlock_script: Script::new(&[0x51, 0x52]),
        };
        let library =
            pq::Input::<zcash_transparent::bundle::Authorized>::try_from(&input).expect("not null");
        assert_eq!(PqInput::from(&library), input);
    }
}
