//! Oracle for ZIP 273 post-quantum (PQ) lookup strings
//! (`zebra_chain::transparent::pq_address`), checked against `zcash_address`.
//!
//! Operates in two complementary modes:
//! 1. **Raw string mode** (default): feeds raw bytes directly as UTF-8 into Zebra's decoder and
//!    `zcash_address`.
//! 2. **Structured Bech32m mode** (when `data` starts with `0x00`, which is never valid
//!    Bech32m): builds a valid Bech32m-checksummed Revision 0 or Revision 2 Unified Address from
//!    fuzzer-controlled receivers and metadata items via `zcash_address`, then checks the resulting
//!    string through the same differential oracle so mutations reach F4Jumble and item parsing.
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

use zcash_address::unified::{self, Container, Encoding, MetadataItem, Receiver, Uitem};
use zcash_protocol::consensus::NetworkType;

use zebra_chain::parameters::NetworkKind;
use zebra_chain::transparent::pq_address::{self, PqLookup, PqLookupError, MAX_LENGTH};
use zebra_chain::transparent::{PqFormat, PqLock, PqScheme};

const NETWORKS: [NetworkKind; 3] = [
    NetworkKind::Mainnet,
    NetworkKind::Testnet,
    NetworkKind::Regtest,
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
/// re-encoded with a valid Bech32m checksum before running the differential oracle; all other
/// inputs are checked directly as raw UTF-8 strings.
pub fn check_pq_lookup_string(data: &[u8]) -> Outcome {
    if let Some(rest) = data.strip_prefix(&[STRUCTURED_MODE_TAG]) {
        return match encode_structured_ua(rest) {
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

/// Decodes a small structured byte specification into a valid Bech32m-checksummed Unified Address.
fn encode_structured_ua(spec: &[u8]) -> Option<String> {
    if spec.len() < 3 {
        return None;
    }
    let flags = spec[0];
    let network = NETWORKS[usize::from(flags & 0x03) % NETWORKS.len()];
    let revision = if flags & 0x04 == 0 {
        unified::Revision::R2
    } else {
        unified::Revision::R0
    };
    let uppercase = flags & 0x08 != 0;
    let items = build_structured_items(flags, &spec[1..]);

    let address = unified::Address::try_from_items(revision, items).ok()?;
    let encoded = address.encode(&network_type(network));
    Some(if uppercase {
        encoded.to_ascii_uppercase()
    } else {
        encoded
    })
}

fn build_structured_items(flags: u8, payload: &[u8]) -> Vec<Uitem<Receiver>> {
    let mut items = Vec::new();
    let pq_bytes = padded_bytes::<33>(payload, 0);
    if flags & 0x10 == 0 {
        items.push(Uitem::Data(Receiver::PqP2sh(
            unified::PqP2shReceiver::from_bytes(pq_bytes),
        )));
    }
    if flags & 0x20 != 0 {
        items.push(Uitem::Data(Receiver::P2pkh(padded_bytes::<20>(payload, 1))));
    }
    if flags & 0x40 != 0 {
        let height = u32::from_le_bytes(padded_bytes::<4>(payload, 2));
        items.push(Uitem::Metadata(MetadataItem::ExpiryHeight(height)));
    }
    if flags & 0x80 != 0 {
        let meta_tc = 0xC0 + u32::from(payload[0] & 0x1f); // SHOULD-understand 0xC0..=0xDF
        let meta_len = usize::from(payload.get(1).copied().unwrap_or(0) % 16);
        let meta_data = payload
            .iter()
            .skip(2)
            .take(meta_len)
            .copied()
            .collect::<Vec<_>>();
        items.push(Uitem::Metadata(MetadataItem::Unknown {
            typecode: meta_tc,
            data: meta_data,
        }));
    }
    items
}

fn padded_bytes<const N: usize>(src: &[u8], start: usize) -> [u8; N] {
    let mut out = [0u8; N];
    let slice = src.get(start..).unwrap_or(&[]);
    let copy_len = slice.len().min(N);
    out[..copy_len].copy_from_slice(&slice[..copy_len]);
    out
}

/// Returns valid lookup strings for the seed corpus: each network, with the Bonsai scheme,
/// undefined schemes, and metadata-bearing strings (ExpiryHeight and SHOULD-understand metadata).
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

    // Metadata-bearing valid lookup string (ExpiryHeight + SHOULD-understand metadata).
    let mut pq_bytes = [0x33u8; 33];
    pq_bytes[0] = PqScheme::BONSAI.to_u8();
    let with_meta = unified::Address::try_from_items(
        unified::Revision::R2,
        vec![
            Uitem::Data(Receiver::PqP2sh(unified::PqP2shReceiver::from_bytes(
                pq_bytes,
            ))),
            Uitem::Metadata(MetadataItem::ExpiryHeight(4_800_000)),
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
    // Structured seeds: canonical R2 PQ, R2 PQ + ExpiryHeight + SHOULD metadata, R2 PQ + P2PKH,
    // and R0 PQ (rejected by Zebra).
    for flags in [0x00u8, 0x40, 0xC0, 0x20, 0x04, 0xC9] {
        let mut seed = vec![STRUCTURED_MODE_TAG, flags, PqScheme::BONSAI.to_u8()];
        seed.extend_from_slice(&[0x44; 32]);
        seeds.push(seed);
    }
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
    fn structured_mode_covers_metadata_and_rejects_extra_receivers() {
        let mut with_meta = vec![STRUCTURED_MODE_TAG, 0xC0, PqScheme::BONSAI.to_u8()];
        with_meta.extend_from_slice(&[0x55; 32]);
        assert_eq!(check_pq_lookup_string(&with_meta), Outcome::Accepted);

        let mut with_p2pkh = vec![STRUCTURED_MODE_TAG, 0x20, PqScheme::BONSAI.to_u8()];
        with_p2pkh.extend_from_slice(&[0x66; 32]);
        assert_eq!(check_pq_lookup_string(&with_p2pkh), Outcome::Rejected);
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
