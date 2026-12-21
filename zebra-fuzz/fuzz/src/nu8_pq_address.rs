//! Oracle for ZIP 273 post-quantum (PQ) lookup strings
//! (`zebra_chain::transparent::pq_address`), checked against `zcash_address`.
//!
//! Operates in two complementary modes:
//! 1. **Raw string mode** (default): feeds raw bytes directly as UTF-8 into Zebra's decoder and
//!    `zcash_address`.
//! 2. **Structured Bech32m mode** (when `data` starts with `0x00`, which is never valid
//!    Bech32m): builds a raw ZIP 316 item sequence with fuzzer-chosen HRP, typecodes, and lengths
//!    (including `ExpiryHeight`, `ExpiryTime`, unknown SHOULD/MUST-understand metadata,
//!    wrong-length metadata, and unknown data receivers), applies F4Jumble, and encodes with a
//!    valid Bech32m checksum before running the same differential oracle.
//!
//! Differential contract:
//! - If Zebra accepts a string, `zcash_address` decodes it as a Revision 2 Unified Address for
//!   the same network whose only data receiver is the same PQ P2SH receiver.
//! - If `zcash_address` decodes a string of at most [`MAX_LENGTH`] bytes as a Revision 2 address
//!   whose only data receiver is a PQ P2SH receiver (with or without accepted metadata items),
//!   Zebra accepts it for that network unless its stricter Bech32m padding check rejects a
//!   non-canonical spelling.
//!
//! For each accepted string, the oracle also checks canonical lowercase re-encoding, uppercase
//! acceptance, mixed-case rejection, network isolation, and `PqLock` round-tripping.

use bech32::Hrp;
use zcash_address::unified::{
    self, Bech32mZip316, Container, Encoding, MetadataItem, Receiver, Uitem,
};
use zcash_protocol::consensus::NetworkType;

use zebra_chain::parameters::NetworkKind;
use zebra_chain::serialization::{CompactSize64, ZcashSerialize};
use zebra_chain::transparent::pq_address::{self, PqLookup, PqLookupError, MAX_LENGTH};
use zebra_chain::transparent::{PqFormat, PqLock, PqScheme};

const NETWORKS: [NetworkKind; 3] = [
    NetworkKind::Mainnet,
    NetworkKind::Testnet,
    NetworkKind::Regtest,
];

/// Every Unified Address HRP across Mainnet, Testnet, and Regtest (R2 `tu`, R2 `zu`, R0 `u`).
const UA_HRPS: [&str; 9] = [
    "tu",
    "tutest",
    "turegtest",
    "zu",
    "zutest",
    "zuregtest",
    "u",
    "utest",
    "uregtest",
];

/// Tag byte selecting structured Bech32m re-encoding mode (never valid in raw Bech32m).
const STRUCTURED_MODE_TAG: u8 = 0x00;

fn network_type(network: NetworkKind) -> NetworkType {
    match network {
        NetworkKind::Mainnet => NetworkType::Main,
        NetworkKind::Testnet => NetworkType::Test,
        NetworkKind::Regtest => NetworkType::Regtest,
    }
}

fn network_kind(network: NetworkType) -> NetworkKind {
    match network {
        NetworkType::Main => NetworkKind::Mainnet,
        NetworkType::Test => NetworkKind::Testnet,
        NetworkType::Regtest => NetworkKind::Regtest,
    }
}

/// The `zcash_address` receiver that `lookup` names.
fn receiver(lookup: &PqLookup) -> Receiver {
    let mut bytes = [0; 33];
    bytes[0] = lookup.scheme();
    bytes[1..].copy_from_slice(lookup.commitment());
    Receiver::PqP2sh(unified::PqP2shReceiver::from_bytes(bytes))
}

/// What the oracle did with an input, for tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Zebra rejected the string on every network.
    Rejected,
    /// Zebra accepted the string on a network, and every check passed.
    Accepted,
}

/// Runs every check on `data`. Panics if a check fails.
///
/// Inputs starting with `0x00` are interpreted as structured Unified Address specifications
/// encoded with F4Jumble and a valid Bech32m checksum before running the differential oracle; all
/// other inputs are checked directly as raw UTF-8 strings.
pub fn check_pq_lookup_string(data: &[u8]) -> Outcome {
    if let Some(rest) = data.strip_prefix(&[STRUCTURED_MODE_TAG]) {
        return match StructuredUaSpec::from_bytes(rest).and_then(StructuredUaSpec::encode) {
            Some(encoded) => check_raw_lookup_string(&encoded),
            None => Outcome::Rejected,
        };
    }

    let Ok(s) = std::str::from_utf8(data) else {
        return Outcome::Rejected;
    };
    check_raw_lookup_string(s)
}

fn check_raw_lookup_string(s: &str) -> Outcome {
    let mut accepted = None;
    for network in NETWORKS {
        match pq_address::parse(s, network) {
            Ok(lookup) => {
                assert!(
                    accepted.is_none(),
                    "a lookup string is accepted on at most one network",
                );
                check_accepted(s, &lookup, network);
                accepted = Some(network);
            }
            Err(PqLookupError::TooLong(len)) => assert_eq!(len, s.len()),
            Err(_) => {
                assert!(
                    s.len() <= MAX_LENGTH,
                    "a string longer than MAX_LENGTH must be rejected as too long",
                );
            }
        }
    }

    // Reverse check: any MAX_LENGTH-bounded Revision 2 UA whose sole data receiver is PQ P2SH
    // (regardless of valid metadata items) must be accepted by Zebra.
    if s.len() <= MAX_LENGTH {
        check_zcash_address_agreement(s, accepted);
    }

    match accepted {
        Some(_) => Outcome::Accepted,
        None => Outcome::Rejected,
    }
}

/// Checks that any `MAX_LENGTH`-bounded string `zcash_address` decodes as a Revision 2 address
/// whose only data receiver is a PQ P2SH receiver (including metadata-bearing addresses) is also
/// accepted by Zebra, allowing `InvalidPadding` only for non-canonical spellings.
fn check_zcash_address_agreement(s: &str, accepted: Option<NetworkKind>) {
    let Ok((found, unified::Revision::R2, address)) = unified::Address::decode(s) else {
        return;
    };
    if !matches!(address.items().as_slice(), [Receiver::PqP2sh(_)]) {
        return;
    }

    let network = network_kind(found);
    match pq_address::parse(s, network) {
        Ok(lookup) => {
            assert_eq!(accepted, Some(network));
            assert_eq!(address.items(), vec![receiver(&lookup)]);
        }
        Err(PqLookupError::InvalidPadding) => {
            let canonical_spelling = address.encode(&found);
            assert!(
                !s.eq_ignore_ascii_case(&canonical_spelling),
                "Zebra rejected canonical Bech32m spelling as InvalidPadding: {s}",
            );
        }
        Err(error) => panic!(
            "zcash_address decodes a lookup string that Zebra rejects on {network:?}: {error:?}"
        ),
    }
}

/// Checks a string that Zebra accepted on `network`.
fn check_accepted(s: &str, lookup: &PqLookup, network: NetworkKind) {
    // zcash_address reads the same data receiver from the string.
    let (found, revision, address) = unified::Address::decode(s)
        .unwrap_or_else(|error| panic!("zcash_address rejects a lookup string: {error:?}"));
    assert_eq!(found, network_type(network));
    assert_eq!(revision, unified::Revision::R2);
    assert_eq!(address.items(), vec![receiver(lookup)]);

    let canonical = lookup.canonical();
    assert!(canonical.len() <= MAX_LENGTH);
    assert_eq!(canonical, canonical.to_ascii_lowercase());
    assert_eq!(
        pq_address::encode(network, lookup.scheme(), lookup.commitment()),
        canonical,
    );
    assert_eq!(pq_address::parse(canonical, network).as_ref(), Ok(lookup));
    assert_eq!(
        pq_address::parse(&canonical.to_ascii_uppercase(), network).as_ref(),
        Ok(lookup),
    );

    check_case_and_network_isolation(canonical, network);
    check_lock_round_trip(lookup, canonical, network);
}

fn check_case_and_network_isolation(canonical: &str, network: NetworkKind) {
    let mut mixed = canonical.as_bytes().to_vec();
    mixed[0] = mixed[0].to_ascii_uppercase();
    let mixed = String::from_utf8(mixed).expect("ASCII");
    assert_eq!(
        pq_address::parse(&mixed, network),
        Err(PqLookupError::MixedCase)
    );

    for other in NETWORKS.into_iter().filter(|other| *other != network) {
        assert_eq!(
            pq_address::parse(canonical, other),
            Err(PqLookupError::WrongNetwork {
                expected: other,
                found: network,
            }),
        );
    }
}

fn check_lock_round_trip(lookup: &PqLookup, canonical: &str, network: NetworkKind) {
    match lookup.lock() {
        Some(lock) => {
            assert_eq!(lookup.scheme(), PqScheme::BONSAI.to_u8());
            assert!(lock.is_defined());
            assert_eq!(&lock.commitment, lookup.commitment());
            assert_eq!(PqLock::from_lookup_key(&lock.lookup_key()), Some(lock));
            assert_eq!(
                pq_address::encode_lock(network, &lock).as_deref(),
                Some(canonical)
            );
        }
        None => assert_ne!(lookup.scheme(), PqScheme::BONSAI.to_u8()),
    }

    let other_format = PqLock {
        format: PqFormat::from_u8(1),
        scheme: PqScheme::from_u8(lookup.scheme()),
        commitment: *lookup.commitment(),
    };
    assert_eq!(pq_address::encode_lock(network, &other_format), None);
}

/// Fuzzer-controlled raw ZIP 316 item specification re-encoded with F4Jumble and Bech32m.
struct StructuredUaSpec<'a> {
    hrp: &'static str,
    uppercase: bool,
    include_pq: bool,
    extra_count: usize,
    payload: &'a [u8],
}

impl<'a> StructuredUaSpec<'a> {
    fn from_bytes(spec: &'a [u8]) -> Option<Self> {
        let (&flags, payload) = spec.split_first()?;
        if payload.is_empty() {
            return None;
        }
        let hrp_index = usize::from(flags & 0x0f) % UA_HRPS.len();
        Some(Self {
            hrp: UA_HRPS[hrp_index],
            uppercase: flags & 0x10 != 0,
            include_pq: flags & 0x20 == 0,
            extra_count: usize::from((flags >> 6) & 0x03),
            payload,
        })
    }

    fn encode(self) -> Option<String> {
        let mut raw = Vec::new();
        let mut cursor = self.payload;

        if self.include_pq {
            let mut pq_data = [0u8; 33];
            let copy_len = cursor.len().min(pq_data.len());
            pq_data[..copy_len].copy_from_slice(&cursor[..copy_len]);
            append_zip316_item(&mut raw, 0x04, &pq_data);
            cursor = &cursor[copy_len..];
        }

        for _ in 0..self.extra_count {
            let Some((typecode, item_data, next)) = take_fuzzed_item(cursor) else {
                break;
            };
            append_zip316_item(&mut raw, typecode, item_data);
            cursor = next;
        }

        let mut pad = [0u8; 16];
        pad[..self.hrp.len()].copy_from_slice(self.hrp.as_bytes());
        raw.extend_from_slice(&pad);

        f4jumble::f4jumble_mut(&mut raw).ok()?;
        let encoded = bech32::encode::<Bech32mZip316>(Hrp::parse_unchecked(self.hrp), &raw).ok()?;
        Some(if self.uppercase {
            encoded.to_ascii_uppercase()
        } else {
            encoded
        })
    }
}

fn append_zip316_item(out: &mut Vec<u8>, typecode: u64, data: &[u8]) {
    let data_len = u64::try_from(data.len()).expect("fuzz slice length fits in u64");
    for value in [typecode, data_len] {
        CompactSize64::from(value)
            .zcash_serialize(&mut *out)
            .expect("writing to a Vec cannot fail");
    }
    out.extend_from_slice(data);
}

/// Reads one fuzzer-controlled `(typecode, data)` item covering 1-byte and multi-byte typecodes
/// (including `0xE0` ExpiryHeight, `0xE1` ExpiryTime, `0xE2..=0xFC` MUST-understand metadata,
/// `0xC0..=0xDF` SHOULD-understand metadata, and unknown data receivers) with arbitrary lengths.
fn take_fuzzed_item(input: &[u8]) -> Option<(u64, &[u8], &[u8])> {
    let (&tc_byte, rest) = input.split_first()?;
    let (typecode, rest) = if tc_byte == 0xFF {
        let (hdr, tail) = rest.split_at_checked(2)?;
        (u64::from(u16::from_le_bytes([hdr[0], hdr[1]])), tail)
    } else {
        (u64::from(tc_byte), rest)
    };
    let (&len_byte, tail) = rest.split_first()?;
    let len = usize::from(len_byte).min(tail.len());
    let (data, next) = tail.split_at(len);
    Some((typecode, data, next))
}

/// Returns valid lookup strings for the seed corpus: each network, with the Bonsai scheme,
/// undefined schemes, and metadata-bearing strings (ExpiryHeight, ExpiryTime, SHOULD-understand).
pub fn seed_lookup_strings() -> Vec<String> {
    let mut seeds = Vec::new();
    for network in NETWORKS {
        for (scheme, fill) in [(PqScheme::BONSAI.to_u8(), 0x11), (0x00, 0x22), (0xff, 0xee)] {
            seeds.push(pq_address::encode(
                network,
                scheme,
                &[fill; pq_address::COMMITMENT_LEN],
            ));
        }
    }

    // Metadata-bearing valid lookup string (ExpiryHeight + ExpiryTime + SHOULD-understand).
    let mut pq_bytes = [0x33u8; 33];
    pq_bytes[0] = PqScheme::BONSAI.to_u8();
    let with_meta = unified::Address::try_from_items(
        unified::Revision::R2,
        vec![
            Uitem::Data(Receiver::PqP2sh(unified::PqP2shReceiver::from_bytes(
                pq_bytes,
            ))),
            Uitem::Metadata(MetadataItem::ExpiryHeight(4_800_000)),
            Uitem::Metadata(MetadataItem::ExpiryTime(1_800_000_000)),
            Uitem::Metadata(MetadataItem::Unknown {
                typecode: 0xC0,
                data: vec![0xaa, 0xbb],
            }),
        ],
    )
    .expect("valid metadata-bearing R2 address");
    seeds.push(with_meta.encode(&NetworkType::Main));
    seeds
}

/// Returns raw and structured byte inputs for the seed corpus.
pub fn seed_inputs() -> Vec<Vec<u8>> {
    let mut seeds: Vec<Vec<u8>> = seed_lookup_strings()
        .into_iter()
        .map(String::into_bytes)
        .collect();

    // Helper for structured seeds: `tu` HRP + PQ receiver + 1 extra fuzzed item.
    let make_structured = |flags: u8, extra: &[u8]| {
        let mut seed = vec![STRUCTURED_MODE_TAG, flags, PqScheme::BONSAI.to_u8()];
        seed.extend_from_slice(&[0x44; 32]);
        seed.extend_from_slice(extra);
        seed
    };

    // Canonical R2 PQ, valid ExpiryTime (0xE1, 8 bytes), wrong-length ExpiryHeight (0xE0, 3 bytes),
    // unknown MUST-understand metadata (0xE2), unknown SHOULD-understand (0xC0), unknown receiver
    // (0x05), and R0 HRP (`u`).
    seeds.push(make_structured(0x00, &[]));
    seeds.push(make_structured(0x40, &[0xE1, 8, 1, 2, 3, 4, 5, 6, 7, 8]));
    seeds.push(make_structured(0x40, &[0xE0, 3, 1, 2, 3]));
    seeds.push(make_structured(0x40, &[0xE2, 2, 0xaa, 0xbb]));
    seeds.push(make_structured(0x40, &[0xC0, 2, 0x11, 0x22]));
    seeds.push(make_structured(0x40, &[0x05, 4, 9, 8, 7, 6]));
    seeds.push(make_structured(0x06, &[])); // HRP index 6 = "u" (Revision 0)
    seeds
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_seed_strings_on_their_network() {
        for seed in seed_lookup_strings() {
            assert_eq!(check_pq_lookup_string(seed.as_bytes()), Outcome::Accepted);
            assert_eq!(
                check_pq_lookup_string(seed.to_ascii_uppercase().as_bytes()),
                Outcome::Accepted
            );
        }
    }

    #[test]
    fn structured_mode_covers_expiry_time_must_understand_and_unknown_receivers() {
        let make = |extra: &[u8]| {
            let mut seed = vec![STRUCTURED_MODE_TAG, 0x40, PqScheme::BONSAI.to_u8()];
            seed.extend_from_slice(&[0x55; 32]);
            seed.extend_from_slice(extra);
            seed
        };

        // Valid ExpiryTime (0xE1, 8 bytes) is accepted.
        assert_eq!(
            check_pq_lookup_string(&make(&[0xE1, 8, 1, 2, 3, 4, 5, 6, 7, 8])),
            Outcome::Accepted
        );
        // Wrong-length ExpiryHeight (0xE0, 3 bytes) is rejected by both parsers.
        assert_eq!(
            check_pq_lookup_string(&make(&[0xE0, 3, 1, 2, 3])),
            Outcome::Rejected
        );
        // Unknown MUST-understand metadata (0xE2) is rejected by both parsers.
        assert_eq!(
            check_pq_lookup_string(&make(&[0xE2, 2, 0xaa, 0xbb])),
            Outcome::Rejected
        );
        // Unknown data receiver (0x05) beside PQ receiver is rejected by Zebra.
        assert_eq!(
            check_pq_lookup_string(&make(&[0x05, 4, 1, 2, 3, 4])),
            Outcome::Rejected
        );
    }

    #[test]
    fn rejects_long_corrupt_and_non_utf8_input_without_panicking() {
        assert_eq!(
            check_pq_lookup_string(&vec![b't'; MAX_LENGTH + 10]),
            Outcome::Rejected
        );
        assert_eq!(check_pq_lookup_string(&[0xff, 0xfe]), Outcome::Rejected);

        let mut corrupt = seed_lookup_strings().remove(0).into_bytes();
        let last = corrupt.len() - 1;
        corrupt[last] = if corrupt[last] == b'q' { b'p' } else { b'q' };
        assert_eq!(check_pq_lookup_string(&corrupt), Outcome::Rejected);
    }
}
