//! Lookup strings: [ZIP 316] Revision 2 Unified Addresses that name one post-quantum (PQ)
//! P2SH receiver.
//!
//! A wallet names a PQ key to a node with a lookup string. A lookup string is a Revision 2
//! `tu` Unified Address whose only data item is one PQ P2SH receiver. [`parse`] accepts
//! exactly those strings. It returns the receiver and the canonical string. [`encode`]
//! writes the canonical string of a receiver.
//!
//! # Why a Unified Address
//!
//! - ZIP 316 Revision 2 already allows a `tu` address that holds only transparent
//!   receivers, and a PQ receiver is transparent. A lookup string therefore needs no new
//!   address kind.
//! - Old software fails closed. A parser without Revision 2 rejects the `tu` prefix. A
//!   Revision 2 parser without typecode `0x04` reads an unknown receiver, which it cannot
//!   pay. Neither parser reads a PQ key as an empty transparent address.
//!
//! # The rule
//!
//! The rule is stricter than Unified Address validity, so that one string names one key:
//!
//! - The string is at most [`MAX_LENGTH`] bytes long. [`parse`] checks the length before
//!   it decodes the string. ZIP 316 allows Unified Addresses of several MiB, and F4Jumble
//!   runs over the whole encoding, so the limit bounds the work that a caller can request.
//! - The string follows [BIP 350]. [`parse`] accepts an all-lowercase or an all-uppercase
//!   string. It rejects a mixed-case string, non-zero padding bits and more than four
//!   padding bits.
//! - The address is a Revision 2 `tu` address for the expected network: `tu` on Mainnet,
//!   `tutest` on every test network and `turegtest` on Regtest.
//! - Its only data item is one PQ P2SH receiver. A data item of any other type, including
//!   an unknown type, makes the string invalid. Each string then names exactly one key.
//! - [`parse`] ignores Address Expiry items, because an expired address can still hold
//!   coins. Every other MUST-understand metadata item makes the string invalid, as ZIP 316
//!   requires. [`parse`] ignores unknown SHOULD-understand metadata items.
//!
//! # The receiver
//!
//! Typecode `0x04` selects PQ output format 0. Its data is 33 bytes: the scheme byte, then
//! the 32-byte commitment. Bonsai is scheme 1.
//!
//! [`parse`] accepts every scheme byte, because a consumer of an address must not reject a
//! receiver whose scheme it does not know. Consensus rejects an output that pays a scheme
//! that is not defined, so a key with an unknown scheme holds no coins. [`PqLookup::lock`]
//! returns no lock for that key, and an address RPC reports a zero balance for it.
//!
//! The draft ZIP *Post-Quantum Transparent Protocol* (zcash/zips#1518) assigns typecode
//! `0x04` provisionally. Every lookup string changes if the ZIP assigns another typecode.
//!
//! # The canonical string
//!
//! Every spelling of one key on one network has one canonical string: the lowercase
//! encoding without metadata items. [`PqLookup::canonical`] returns it, and [`encode`] and
//! [`encode_lock`] write it. A reply names a key by its canonical string, whatever spelling
//! the caller sent. Two spellings of one key therefore get one entry in a reply.
//!
//! # A lookup string is not a payment address
//!
//! - A PQ commitment is not a transparent address. An RPC response that lists transparent
//!   receivers, such as `z_listunifiedreceivers`, therefore omits a PQ receiver.
//! - The block template cannot pay a PQ receiver. A lookup string therefore cannot be a
//!   miner address.
//!
//! # Why Zebra parses lookup strings itself
//!
//! `zcash_address` parses the PQ receiver only under `--cfg zcash_unstable="nu8"`, and Zebra
//! does not set that cfg. Without it, `zcash_address` reads typecode `0x04` as an unknown
//! receiver of any length. It then accepts strings that the rule rejects: typecode `0x04`
//! under the `zu` prefix, in Revision 0, beside a P2PKH, P2SH or Sapling receiver, or with
//! non-zero padding bits. It also rejects an all-uppercase string, and it encodes the
//! receiver under the `zu` prefix. This module therefore decodes the Bech32m string,
//! inverts F4Jumble and parses the items itself.
//!
//! The rule follows the `pq_lookup` module of `zcash_address` in librustzcash, and this
//! module passes the same test vectors.
//!
//! [ZIP 316]: https://zips.z.cash/zip-0316
//! [BIP 350]: https://github.com/bitcoin/bips/blob/master/bip-0350.mediawiki

// TODO(zcash/zips#1518): Link the ZIP once it has a number, and drop "draft".

use bech32::{
    primitives::decode::{
        CharError, CheckedHrpstring, CheckedHrpstringError, UncheckedHrpstringError,
    },
    Hrp,
};
use zcash_address::{
    constants::{mainnet, regtest, testnet},
    unified::{Bech32mZip316, ParseError, Typecode},
};
use zcash_transparent::bundle::{PqFormat, PqScheme};

use crate::{
    parameters::NetworkKind,
    serialization::{CompactSize64, ZcashDeserialize, ZcashSerialize},
    transparent::PqLock,
};

#[cfg(test)]
mod tests;

/// The length in bytes of the longest lookup string that [`parse`] decodes.
///
/// A lookup string without metadata items is 91 characters long on Mainnet and 98 on
/// Regtest. The two Address Expiry items add 26 characters.
pub const MAX_LENGTH: usize = 256;

/// The length in bytes of a PQ P2SH commitment.
pub const COMMITMENT_LEN: usize = 32;

/// The typecode of a PQ P2SH receiver, which the draft ZIP assigns provisionally.
const PQ_P2SH_TYPECODE: u32 = 0x04;

/// The PQ output format of the lock that a PQ P2SH receiver names.
const PQ_P2SH_FORMAT: PqFormat = PqFormat::ZERO;

/// The length in bytes of a PQ P2SH receiver: the scheme byte, then the commitment.
const PQ_P2SH_RECEIVER_LEN: usize = 1 + COMMITMENT_LEN;

/// The typecodes of the transparent receivers that ZIP 316 defines.
const P2PKH_TYPECODE: u32 = 0x00;
const P2SH_TYPECODE: u32 = 0x01;

/// The typecodes of the shielded receivers that ZIP 316 defines.
const SAPLING_TYPECODE: u32 = 0x02;
const ORCHARD_TYPECODE: u32 = 0x03;

/// The typecodes of the Address Expiry metadata items.
const EXPIRY_HEIGHT_TYPECODE: u32 = 0xE0;
const EXPIRY_TIME_TYPECODE: u32 = 0xE1;

/// The range of metadata typecodes. A typecode below [`MUST_UNDERSTAND_MIN`] is
/// SHOULD-understand.
const METADATA_MIN: u32 = 0xC0;
const MUST_UNDERSTAND_MIN: u32 = 0xE0;
const METADATA_MAX: u32 = 0xFC;

/// The largest typecode that ZIP 316 allows, which is the largest CompactSize value.
const TYPECODE_MAX: u32 = 0x0200_0000;

/// The length in bytes of the padding that ZIP 316 appends before F4Jumble.
const PADDING_LEN: usize = 16;

/// A PQ P2SH receiver that a lookup string names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PqLookup {
    /// The scheme byte of the receiver.
    scheme: u8,
    /// The commitment of the receiver.
    commitment: [u8; COMMITMENT_LEN],
    /// The canonical lookup string of the receiver.
    canonical: String,
}

impl PqLookup {
    /// Returns the scheme byte of the receiver. The byte can name a scheme that Zebra does
    /// not define.
    pub fn scheme(&self) -> u8 {
        self.scheme
    }

    /// Returns the commitment of the receiver.
    pub fn commitment(&self) -> &[u8; COMMITMENT_LEN] {
        &self.commitment
    }

    /// Returns the lock that the receiver names, or `None` if consensus rules do not define
    /// its scheme.
    ///
    /// Consensus rejects an output whose lock is not defined, so no coin has a lock that
    /// this method does not return.
    pub fn lock(&self) -> Option<PqLock> {
        let lock = PqLock {
            format: PQ_P2SH_FORMAT,
            scheme: PqScheme::from_u8(self.scheme),
            commitment: self.commitment,
        };
        PqLock::from_lookup_key(&lock.lookup_key())
    }

    /// Returns the canonical lookup string of the receiver. [`encode`] returns the same
    /// string for the receiver and the network that the caller passed to [`parse`].
    pub fn canonical(&self) -> &str {
        &self.canonical
    }

    /// Returns the canonical lookup string of the receiver, and consumes this value.
    pub fn into_canonical(self) -> String {
        self.canonical
    }
}

/// An error that [`parse`] returns.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum PqLookupError {
    /// The string is longer than [`MAX_LENGTH`]. The value is the length of the string in
    /// bytes.
    #[error("Lookup string is {0} bytes long, more than the maximum of {MAX_LENGTH}")]
    TooLong(usize),

    /// The string has both uppercase and lowercase characters.
    #[error("Lookup string has uppercase and lowercase characters")]
    MixedCase,

    /// The Bech32m padding bits are non-zero, or there are more than four of them.
    #[error("Lookup string has invalid Bech32m padding bits")]
    InvalidPadding,

    /// The string is not a valid Unified Address.
    #[error("Invalid Unified Address: {0}")]
    InvalidAddress(#[source] ParseError),

    /// The address is for a network other than the expected one.
    #[error("Lookup string is for network {found:?}, expected {expected:?}")]
    WrongNetwork {
        /// The network that the caller expected.
        expected: NetworkKind,
        /// The network of the address.
        found: NetworkKind,
    },

    /// The address is a Revision 0 Unified Address.
    #[error("Lookup string is not a Revision 2 Unified Address")]
    NotRevision2,

    /// The data items of the address are not exactly one PQ P2SH receiver.
    #[error(
        "Lookup string must hold exactly one post-quantum P2SH receiver and no other receiver"
    )]
    NotSinglePqP2shReceiver,
}

/// Encodes the canonical lookup string of a PQ P2SH receiver.
///
/// Returns the lowercase Revision 2 `tu` Unified Address for `network` whose only item is
/// the receiver with `scheme` and `commitment`.
pub fn encode(network: NetworkKind, scheme: u8, commitment: &[u8; COMMITMENT_LEN]) -> String {
    let hrp = tu_hrp(network);

    let receiver_len = u64::try_from(PQ_P2SH_RECEIVER_LEN).expect("a 33-byte length fits in a u64");
    let mut encoding = Vec::new();
    for value in [u64::from(PQ_P2SH_TYPECODE), receiver_len] {
        CompactSize64::from(value)
            .zcash_serialize(&mut encoding)
            .expect("writing to a Vec cannot fail");
    }
    encoding.push(scheme);
    encoding.extend_from_slice(commitment);
    encoding.extend_from_slice(&hrp_padding(hrp));

    f4jumble::f4jumble_mut(&mut encoding)
        .expect("a 51-byte encoding is within the lengths that F4Jumble accepts");
    bech32::encode::<Bech32mZip316>(Hrp::parse_unchecked(hrp), &encoding)
        .expect("a 51-byte encoding is shorter than the Bech32m code length")
}

/// Encodes the canonical lookup string of `lock`.
///
/// Returns `None` if `lock` has a format other than 0, because a PQ P2SH receiver names only
/// format 0 locks.
pub fn encode_lock(network: NetworkKind, lock: &PqLock) -> Option<String> {
    (lock.format == PQ_P2SH_FORMAT).then(|| encode(network, lock.scheme.to_u8(), &lock.commitment))
}

/// Returns `true` if `s` starts with the human-readable part of a `tu` address and the
/// separator, in either case: `tu1`, `tutest1` or `turegtest1`.
///
/// A caller that accepts several kinds of address uses this to treat `s` as a lookup string,
/// and to report why [`parse`] refuses it. No transparent address starts with these prefixes.
pub fn has_lookup_prefix(s: &str) -> bool {
    [
        NetworkKind::Mainnet,
        NetworkKind::Testnet,
        NetworkKind::Regtest,
    ]
    .map(tu_hrp)
    .iter()
    .any(|hrp| {
        s.get(..hrp.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(hrp))
            && s.as_bytes().get(hrp.len()) == Some(&b'1')
    })
}

/// Parses a lookup string for `network`.
///
/// `s` must not have leading or trailing whitespace. See the [module documentation](self)
/// for the rule.
///
/// # Errors
///
/// Returns the error for the first rule that `s` breaks.
pub fn parse(s: &str, network: NetworkKind) -> Result<PqLookup, PqLookupError> {
    if s.len() > MAX_LENGTH {
        return Err(PqLookupError::TooLong(s.len()));
    }

    // `CheckedHrpstring` verifies the checksum, and it accepts an all-uppercase string.
    let checked = CheckedHrpstring::new::<Bech32mZip316>(s).map_err(|e| match e {
        CheckedHrpstringError::Parse(UncheckedHrpstringError::Char(CharError::MixedCase)) => {
            PqLookupError::MixedCase
        }
        _ => PqLookupError::InvalidAddress(ParseError::NotUnified),
    })?;
    let hrp = checked.hrp().to_lowercase();
    let (found, prefix) = prefix(&hrp)
        .ok_or_else(|| PqLookupError::InvalidAddress(ParseError::UnknownPrefix(hrp.clone())))?;
    if found != network {
        return Err(PqLookupError::WrongNetwork {
            expected: network,
            found,
        });
    }
    if prefix == Prefix::Revision0 {
        return Err(PqLookupError::NotRevision2);
    }
    checked
        .validate_segwit_padding()
        .map_err(|_| PqLookupError::InvalidPadding)?;
    let items = decode_items(&hrp, prefix, checked.byte_iter().collect())
        .map_err(PqLookupError::InvalidAddress)?;

    // `decode_items` has enforced every structural rule: the item order and uniqueness, the
    // receiver lengths, the Address Expiry encodings and the MUST-understand rule. The
    // lookup rule adds one check: the only data item is a PQ P2SH receiver.
    let mut data_items = items.iter().filter(|item| item.kind.is_data());
    let (scheme, commitment) = match (data_items.next().map(|item| &item.kind), data_items.next()) {
        (Some(ItemKind::PqP2sh { scheme, commitment }), None) => (*scheme, *commitment),
        _ => return Err(PqLookupError::NotSinglePqP2shReceiver),
    };

    Ok(PqLookup {
        scheme,
        commitment,
        canonical: encode(network, scheme, &commitment),
    })
}

/// The kind of Unified Address that a human-readable part names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Prefix {
    /// A Revision 0 address: `u`, `utest` or `uregtest`.
    Revision0,
    /// A Revision 2 address without transparent receivers: `zu`, `zutest` or `zuregtest`.
    Shielded,
    /// A Revision 2 address that can hold transparent receivers: `tu`, `tutest` or
    /// `turegtest`.
    TransparentIncluding,
}

/// Returns the network and the kind of Unified Address that the lowercase human-readable
/// part `hrp` names, or `None` if `hrp` is not a Unified Address prefix.
fn prefix(hrp: &str) -> Option<(NetworkKind, Prefix)> {
    [
        (
            NetworkKind::Mainnet,
            mainnet::HRP_UNIFIED_ADDRESS,
            Prefix::Revision0,
        ),
        (
            NetworkKind::Testnet,
            testnet::HRP_UNIFIED_ADDRESS,
            Prefix::Revision0,
        ),
        (
            NetworkKind::Regtest,
            regtest::HRP_UNIFIED_ADDRESS,
            Prefix::Revision0,
        ),
        (
            NetworkKind::Mainnet,
            mainnet::HRP_UNIFIED_ADDRESS_R2,
            Prefix::Shielded,
        ),
        (
            NetworkKind::Testnet,
            testnet::HRP_UNIFIED_ADDRESS_R2,
            Prefix::Shielded,
        ),
        (
            NetworkKind::Regtest,
            regtest::HRP_UNIFIED_ADDRESS_R2,
            Prefix::Shielded,
        ),
        (
            NetworkKind::Mainnet,
            mainnet::HRP_UNIFIED_ADDRESS_R2_TI,
            Prefix::TransparentIncluding,
        ),
        (
            NetworkKind::Testnet,
            testnet::HRP_UNIFIED_ADDRESS_R2_TI,
            Prefix::TransparentIncluding,
        ),
        (
            NetworkKind::Regtest,
            regtest::HRP_UNIFIED_ADDRESS_R2_TI,
            Prefix::TransparentIncluding,
        ),
    ]
    .into_iter()
    .find(|(_, candidate, _)| *candidate == hrp)
    .map(|(network, _, prefix)| (network, prefix))
}

/// Returns the `tu` human-readable part of `network`.
fn tu_hrp(network: NetworkKind) -> &'static str {
    match network {
        NetworkKind::Mainnet => mainnet::HRP_UNIFIED_ADDRESS_R2_TI,
        NetworkKind::Testnet => testnet::HRP_UNIFIED_ADDRESS_R2_TI,
        NetworkKind::Regtest => regtest::HRP_UNIFIED_ADDRESS_R2_TI,
    }
}

/// Returns the ZIP 316 padding for `hrp`: the human-readable part, then zero bytes.
///
/// `hrp` must be a Unified Address prefix. Every such prefix is shorter than the padding.
fn hrp_padding(hrp: &str) -> [u8; PADDING_LEN] {
    let mut padding = [0; PADDING_LEN];
    padding[..hrp.len()].copy_from_slice(hrp.as_bytes());
    padding
}

/// An item of a Unified Address.
struct Item {
    /// The typecode of the item.
    typecode: u32,
    /// What the item is, as the lookup rule sees it.
    kind: ItemKind,
}

/// What an item of a Unified Address is, as the lookup rule sees it.
enum ItemKind {
    /// A PQ P2SH receiver.
    PqP2sh {
        /// The scheme byte.
        scheme: u8,
        /// The commitment.
        commitment: [u8; COMMITMENT_LEN],
    },
    /// Any other data item.
    OtherData,
    /// A metadata item that the lookup rule ignores: an Address Expiry item or an unknown
    /// SHOULD-understand item.
    Metadata,
}

impl ItemKind {
    /// Returns `true` for a data item, which is a receiver.
    fn is_data(&self) -> bool {
        !matches!(self, ItemKind::Metadata)
    }
}

/// Decodes the items of a Revision 2 Unified Address.
///
/// `hrp` is the lowercase human-readable part, `prefix` is the kind of address that `hrp`
/// names, and `encoding` is the Bech32m data, which is still jumbled.
///
/// Returns the items in encoding order, or the first ZIP 316 rule that the encoding
/// breaks.
fn decode_items(hrp: &str, prefix: Prefix, mut encoding: Vec<u8>) -> Result<Vec<Item>, ParseError> {
    f4jumble::f4jumble_inv_mut(&mut encoding)
        .map_err(|e| ParseError::InvalidEncoding(format!("F4Jumble decoding failed: {e}")))?;

    // F4Jumble accepts no input shorter than 38 bytes, so the encoding holds the padding.
    let (mut raw, padding) = encoding.split_at(encoding.len() - PADDING_LEN);
    if padding != hrp_padding(hrp) {
        return Err(ParseError::InvalidEncoding(
            "Invalid padding bytes".to_owned(),
        ));
    }

    let mut items = Vec::new();
    while !raw.is_empty() {
        let typecode = read_compact_size(&mut raw, "typecode")?;
        let typecode = u32::try_from(typecode)
            .ok()
            .filter(|typecode| *typecode <= TYPECODE_MAX)
            .ok_or(ParseError::InvalidTypecodeValue(typecode))?;
        let length = read_compact_size(&mut raw, "length")?;
        let data = usize::try_from(length)
            .ok()
            .and_then(|length| raw.get(..length))
            .ok_or_else(|| {
                ParseError::InvalidEncoding(format!(
                    "Truncated: unable to read {length} bytes of item data"
                ))
            })?;
        raw = &raw[data.len()..];
        items.push(Item {
            typecode,
            kind: item_kind(typecode, data)?,
        });
    }

    // ZIP 316 requires strictly ascending typecodes, which also rules out duplicates.
    for pair in items.windows(2) {
        let (previous, typecode) = (pair[0].typecode, pair[1].typecode);
        if typecode < previous {
            return Err(ParseError::InvalidTypecodeOrder);
        }
        if typecode == previous {
            return Err(ParseError::DuplicateTypecode(Typecode::try_from(typecode)?));
        }
        if previous == P2PKH_TYPECODE && typecode == P2SH_TYPECODE {
            return Err(ParseError::BothP2phkAndP2sh);
        }
    }

    if !items.iter().any(|item| item.kind.is_data()) {
        return Err(ParseError::NoDataItems);
    }

    // A `zu` address must not hold a transparent receiver, and a PQ P2SH receiver is
    // transparent.
    let is_transparent = |item: &Item| {
        matches!(
            item.typecode,
            P2PKH_TYPECODE | P2SH_TYPECODE | PQ_P2SH_TYPECODE
        )
    };
    if prefix == Prefix::Shielded && items.iter().any(is_transparent) {
        return Err(ParseError::TransparentReceiverInR2Address);
    }

    Ok(items)
}

/// Reads a canonical CompactSize value from the front of `raw`, and advances `raw` past
/// it. `field` names the value in the error.
fn read_compact_size(raw: &mut &[u8], field: &str) -> Result<u64, ParseError> {
    CompactSize64::zcash_deserialize(raw)
        .map(u64::from)
        .map_err(|e| {
            ParseError::InvalidEncoding(format!(
                "Failed to deserialize CompactSize-encoded {field}: {e}"
            ))
        })
}

/// Checks the data of one item against the rules for its typecode.
///
/// Returns what the item is, or the rule that the data breaks.
fn item_kind(typecode: u32, data: &[u8]) -> Result<ItemKind, ParseError> {
    let invalid_receiver = |e: std::array::TryFromSliceError| {
        ParseError::InvalidEncoding(format!("Invalid address for typecode {typecode}: {e}"))
    };

    match typecode {
        P2PKH_TYPECODE | P2SH_TYPECODE => <[u8; 20]>::try_from(data)
            .map(|_| ItemKind::OtherData)
            .map_err(invalid_receiver),
        SAPLING_TYPECODE | ORCHARD_TYPECODE => <[u8; 43]>::try_from(data)
            .map(|_| ItemKind::OtherData)
            .map_err(invalid_receiver),
        PQ_P2SH_TYPECODE => {
            let [scheme, commitment @ ..] =
                <[u8; PQ_P2SH_RECEIVER_LEN]>::try_from(data).map_err(invalid_receiver)?;
            Ok(ItemKind::PqP2sh { scheme, commitment })
        }
        MUST_UNDERSTAND_MIN..=METADATA_MAX => {
            // The Address Expiry items are the only MUST-understand items that this module
            // understands.
            let expected = match typecode {
                EXPIRY_HEIGHT_TYPECODE => 4,
                EXPIRY_TIME_TYPECODE => 8,
                _ => return Err(ParseError::NotUnderstood(typecode)),
            };
            if data.len() != expected {
                return Err(ParseError::InvalidMetadataLength {
                    typecode,
                    expected,
                    actual: data.len(),
                });
            }
            Ok(ItemKind::Metadata)
        }
        METADATA_MIN..MUST_UNDERSTAND_MIN => Ok(ItemKind::Metadata),
        _ => Ok(ItemKind::OtherData),
    }
}
