//! Tests for lookup strings.

#![allow(clippy::unwrap_in_result)]

use bech32::{
    primitives::{decode::CheckedHrpstring, iter::Fe32IterExt},
    Fe32, Hrp,
};
use proptest::prelude::*;
use serde_json::Value;
use zcash_address::unified::{self, Bech32mZip316, Container, Encoding, ParseError, Typecode};
use zcash_protocol::consensus::NetworkType;

use super::{
    encode, encode_lock, has_lookup_prefix, hrp_padding, parse, PqLookupError, MAX_LENGTH,
};
use crate::{
    parameters::NetworkKind,
    transparent::{PqFormat, PqLock, PqScheme},
};

/// Lookup string vectors written for a lookup string parser in `zcash_address` that the
/// published crate doesn't have. An encoder independent of both parsers wrote them from the
/// specifications.
const VECTORS_JSON: &str = include_str!("pq_ua_lookup_vectors.json");

/// Every network kind, in the order of the vector network names `main`, `test` and
/// `regtest`.
const NETWORKS: [NetworkKind; 3] = [
    NetworkKind::Mainnet,
    NetworkKind::Testnet,
    NetworkKind::Regtest,
];

/// The scheme byte of Bonsai.
const BONSAI: u8 = 1;

fn vectors() -> Value {
    serde_json::from_str(VECTORS_JSON).expect("the vectors file is valid JSON")
}

fn network(name: &str) -> NetworkKind {
    match name {
        "main" => NetworkKind::Mainnet,
        "test" => NetworkKind::Testnet,
        "regtest" => NetworkKind::Regtest,
        _ => panic!("unknown vector network {name}"),
    }
}

fn network_type(network: NetworkKind) -> NetworkType {
    match network {
        NetworkKind::Mainnet => NetworkType::Main,
        NetworkKind::Testnet => NetworkType::Test,
        NetworkKind::Regtest => NetworkType::Regtest,
    }
}

/// Returns the raw encoding of one item whose typecode and length are below 0xFD.
fn item(typecode: u8, data: &[u8]) -> Vec<u8> {
    let length = u8::try_from(data.len()).expect("test items are shorter than 0xFD bytes");
    assert!(typecode < 0xFD && length < 0xFD, "a one-byte CompactSize");
    let mut item = vec![typecode, length];
    item.extend_from_slice(data);
    item
}

/// Returns the raw encoding of a PQ P2SH receiver item.
fn pq_item(scheme: u8, commitment: &[u8; 32]) -> Vec<u8> {
    let mut data = vec![scheme];
    data.extend_from_slice(commitment);
    item(0x04, &data)
}

/// Encodes the raw items `raw` as a Unified Address with the human-readable part `hrp`.
fn encode_raw(hrp: &str, raw: &[u8]) -> String {
    let mut encoding = raw.to_vec();
    encoding.extend_from_slice(&hrp_padding(hrp));
    f4jumble::f4jumble_mut(&mut encoding).expect("test encodings have a valid length");
    bech32::encode::<Bech32mZip316>(Hrp::parse_unchecked(hrp), &encoding)
        .expect("test encodings are short")
}

/// Rewrites the Bech32m string `s` with a valid checksum after `edit` changes its 5-bit
/// data groups.
fn respell(s: &str, edit: impl FnOnce(&mut Vec<Fe32>)) -> String {
    let hrp = CheckedHrpstring::new::<Bech32mZip316>(s)
        .expect("a valid Bech32m string")
        .hrp();
    let data = &s[hrp.len() + 1..s.len() - 6];
    let mut groups: Vec<Fe32> = data
        .chars()
        .map(|c| Fe32::from_char(c).expect("a Bech32 character"))
        .collect();
    edit(&mut groups);
    groups
        .into_iter()
        .with_checksum::<Bech32mZip316>(&hrp)
        .chars()
        .collect()
}

/// Returns `s` with its first character in lowercase and the rest in uppercase.
fn mixed_case(s: &str) -> String {
    let mut mixed = s.to_ascii_uppercase();
    mixed.replace_range(..1, &s[..1].to_ascii_lowercase());
    mixed
}

#[test]
fn max_length_matches_the_vectors() {
    let _init_guard = zebra_test::init();

    assert_eq!(vectors()["max_lookup_length"], MAX_LENGTH);
}

#[test]
fn parse_matches_the_shared_vectors() {
    let _init_guard = zebra_test::init();

    let vectors = vectors();
    let cases = vectors["cases"].as_array().expect("cases is an array");
    assert!(!cases.is_empty());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let network = network(case["network"].as_str().unwrap());
        let address = case["address"].as_str().unwrap();
        let eligible = case["lookup_eligible"].as_bool().unwrap();

        let result = parse(address, network);
        assert_eq!(
            result.is_ok(),
            eligible,
            "{name} ({network:?}): lookup_eligible is {eligible}, parse returned {result:?}"
        );
        let Ok(lookup) = result else { continue };

        let canonical = case["canonical"].as_str().unwrap();
        assert_eq!(lookup.canonical(), canonical, "{name} ({network:?})");
        // Typecode 0x04 implies format 0.
        assert_eq!(case["format"].as_u64(), Some(0), "{name} ({network:?})");
        assert_eq!(
            Some(u64::from(lookup.scheme())),
            case["scheme"].as_u64(),
            "{name} ({network:?})"
        );
        assert_eq!(
            hex::encode(lookup.commitment()),
            case["commitment_hex"].as_str().unwrap(),
            "{name} ({network:?})"
        );
        assert_eq!(
            encode(network, lookup.scheme(), lookup.commitment()),
            canonical
        );
        assert_eq!(
            parse(canonical, network).map(|lookup| lookup.into_canonical()),
            Ok(canonical.to_owned()),
            "{name} ({network:?}): the canonical string is its own canonical string"
        );
    }
}

/// The rule that each ineligible vector breaks first.
fn expected_error(name: &str) -> Option<fn(&PqLookupError) -> bool> {
    use PqLookupError::*;

    fn invalid_encoding(error: &PqLookupError, prefix: &str) -> bool {
        matches!(
            error,
            InvalidAddress(ParseError::InvalidEncoding(message)) if message.starts_with(prefix)
        )
    }

    Some(match name {
        "pq_and_p2pkh"
        | "pq_and_unknown_receiver"
        | "orchard_and_pq"
        | "pq_and_p2sh"
        | "pq_and_sapling"
        | "p2pkh_orchard_and_pq"
        | "orchard_pq_and_unknown_receiver"
        | "orchard_and_pq_with_metadata"
        | "orchard_and_unknown_receiver"
        | "p2pkh_only"
        | "unknown_receiver_only" => |e| *e == NotSinglePqP2shReceiver,
        "orchard_and_pq_revision_0" | "pq_only_revision_0" => |e| *e == NotRevision2,
        "pq_over_length_cap" => |e| matches!(e, TooLong(length) if *length > MAX_LENGTH),
        "pq_wrong_network" => |e| matches!(e, WrongNetwork { .. }),
        "pq_in_zu" | "orchard_and_pq_in_zu" => {
            |e| *e == InvalidAddress(ParseError::TransparentReceiverInR2Address)
        }
        "tpq" => |e| {
            matches!(
                e,
                InvalidAddress(ParseError::UnknownPrefix(prefix)) if prefix.starts_with("tpq")
            )
        },
        "duplicate_pq" => |e| {
            *e == InvalidAddress(ParseError::DuplicateTypecode(
                Typecode::try_from(0x04).unwrap(),
            ))
        },
        "duplicate_expiry_height" => |e| {
            *e == InvalidAddress(ParseError::DuplicateTypecode(
                Typecode::try_from(0xE0).unwrap(),
            ))
        },
        "items_out_of_order" => |e| *e == InvalidAddress(ParseError::InvalidTypecodeOrder),
        "unknown_must_understand_metadata" => {
            |e| *e == InvalidAddress(ParseError::NotUnderstood(0xE2))
        }
        "metadata_only" => |e| *e == InvalidAddress(ParseError::NoDataItems),
        "expiry_height_3_bytes" => |e| {
            *e == InvalidAddress(ParseError::InvalidMetadataLength {
                typecode: 0xE0,
                expected: 4,
                actual: 3,
            })
        },
        "expiry_time_4_bytes" => |e| {
            *e == InvalidAddress(ParseError::InvalidMetadataLength {
                typecode: 0xE1,
                expected: 8,
                actual: 4,
            })
        },
        "pq_receiver_0_bytes"
        | "pq_receiver_20_bytes"
        | "pq_receiver_32_bytes_bare_commitment"
        | "pq_receiver_34_bytes_with_format_prefix" => {
            |e| invalid_encoding(e, "Invalid address for typecode 4")
        }
        "non_minimal_compact_size_typecode" => {
            |e| invalid_encoding(e, "Failed to deserialize CompactSize-encoded typecode")
        }
        "non_minimal_compact_size_length" => {
            |e| invalid_encoding(e, "Failed to deserialize CompactSize-encoded length")
        }
        "padding_names_other_hrp" | "padding_nonzero_byte" => {
            |e| invalid_encoding(e, "Invalid padding bytes")
        }
        "too_short" => |e| invalid_encoding(e, "F4Jumble decoding failed"),
        "nonzero_padding_bits" => |e| *e == InvalidPadding,
        "mixed_case" => |e| *e == MixedCase,
        "bech32_checksum"
        | "bad_checksum"
        | "bad_checksum_with_expiry"
        | "leading_space"
        | "trailing_newline" => |e| *e == InvalidAddress(ParseError::NotUnified),
        _ => return None,
    })
}

#[test]
fn ineligible_vectors_break_the_expected_rule() {
    let _init_guard = zebra_test::init();

    let vectors = vectors();
    for case in vectors["cases"].as_array().unwrap() {
        if case["lookup_eligible"].as_bool().unwrap() {
            continue;
        }
        let name = case["name"].as_str().unwrap();
        let network = network(case["network"].as_str().unwrap());
        let expected = expected_error(name)
            .unwrap_or_else(|| panic!("{name}: the test names no expected error"));
        let error = parse(case["address"].as_str().unwrap(), network)
            .expect_err("an ineligible vector fails");
        assert!(expected(&error), "{name} ({network:?}): {error:?}");
    }
}

#[test]
fn probe_strings_encode_the_zero_commitment() {
    let _init_guard = zebra_test::init();

    let vectors = vectors();
    for (name, network) in ["main", "test", "regtest"].into_iter().zip(NETWORKS) {
        assert_eq!(
            encode(network, BONSAI, &[0; 32]),
            vectors["probe"][name].as_str().unwrap()
        );
    }
}

proptest! {
    /// [`parse`] accepts the lowercase and the all-uppercase spelling of a lookup string,
    /// with or without metadata items, and names the receiver by one canonical string. It
    /// rejects a mixed-case spelling, non-zero padding bits and an extra padding group.
    #[test]
    fn parse_accepts_only_the_bip_350_spellings(
        scheme in any::<u8>(),
        commitment in any::<[u8; 32]>(),
        expiry_height in any::<u32>(),
        network in prop::sample::select(NETWORKS.to_vec()),
    ) {
        let canonical = encode(network, scheme, &commitment);
        let hrp = super::tu_hrp(network);
        let mut raw = pq_item(scheme, &commitment);
        raw.extend(item(0xE0, &expiry_height.to_le_bytes()));
        let with_expiry = encode_raw(hrp, &raw);

        for spelling in [
            canonical.clone(),
            canonical.to_ascii_uppercase(),
            with_expiry.clone(),
            with_expiry.to_ascii_uppercase(),
        ] {
            let lookup = parse(&spelling, network).unwrap();
            prop_assert_eq!(lookup.scheme(), scheme);
            prop_assert_eq!(lookup.commitment(), &commitment);
            prop_assert_eq!(lookup.canonical(), canonical.as_str());
        }

        let nonzero_padding = respell(&canonical, |groups| {
            let last = groups.pop().unwrap();
            groups.push(Fe32::try_from(last.to_u8() | 1).unwrap());
        });
        let extra_group = respell(&canonical, |groups| groups.push(Fe32::Q));
        for spelling in [&canonical, &with_expiry] {
            prop_assert_eq!(parse(&mixed_case(spelling), network), Err(PqLookupError::MixedCase));
        }
        prop_assert_eq!(parse(&nonzero_padding, network), Err(PqLookupError::InvalidPadding));
        prop_assert_eq!(parse(&extra_group, network), Err(PqLookupError::InvalidPadding));
    }

    /// [`encode`] returns a lookup string that is its own canonical string, and that the
    /// `zcash_address` decoder reads as one receiver with typecode `0x04`.
    #[test]
    fn encode_returns_a_canonical_string(
        scheme in any::<u8>(),
        commitment in any::<[u8; 32]>(),
        network in prop::sample::select(NETWORKS.to_vec()),
    ) {
        let canonical = encode(network, scheme, &commitment);
        prop_assert_eq!(&canonical, &canonical.to_ascii_lowercase());
        prop_assert_eq!(
            parse(&canonical, network).map(|lookup| lookup.into_canonical()),
            Ok(canonical.clone())
        );

        // `zcash_address` reads the same PQ P2SH receiver.
        let (found, revision, address) = unified::Address::decode(&canonical).unwrap();
        let mut data = [0; 33];
        data[0] = scheme;
        data[1..].copy_from_slice(&commitment);
        prop_assert_eq!(found, network_type(network));
        prop_assert_eq!(revision, unified::Revision::R2);
        prop_assert_eq!(
            address.items(),
            vec![unified::Receiver::PqP2sh(unified::PqP2shReceiver::from_bytes(data))]
        );
    }
}

#[test]
fn parse_accepts_every_scheme_byte() {
    let _init_guard = zebra_test::init();

    for scheme in [0, BONSAI, 2, 0xFF] {
        let lookup = parse(
            &encode(NetworkKind::Mainnet, scheme, &[7; 32]),
            NetworkKind::Mainnet,
        )
        .expect("an unknown scheme is a valid receiver");
        assert_eq!(lookup.scheme(), scheme);
    }
}

/// Returns a valid Mainnet lookup string of `length` bytes, which pads the address with an
/// unknown SHOULD-understand metadata item.
fn lookup_string_of_length(length: usize) -> String {
    (0..0xFD)
        .map(|metadata_len| {
            let mut raw = pq_item(BONSAI, &[7; 32]);
            raw.extend(item(0xC0, &vec![0; metadata_len]));
            encode_raw("tu", &raw)
        })
        .find(|s| s.len() == length)
        .unwrap_or_else(|| panic!("no lookup string is {length} bytes long"))
}

#[test]
fn parse_decodes_a_string_of_max_length_and_refuses_a_longer_one() {
    let _init_guard = zebra_test::init();

    let canonical = encode(NetworkKind::Mainnet, BONSAI, &[7; 32]);
    let longest = lookup_string_of_length(MAX_LENGTH);
    for spelling in [longest.clone(), longest.to_ascii_uppercase()] {
        assert_eq!(
            parse(&spelling, NetworkKind::Mainnet).map(|lookup| lookup.into_canonical()),
            Ok(canonical.clone())
        );
    }

    let too_long = lookup_string_of_length(MAX_LENGTH + 1);
    assert_eq!(
        parse(&too_long, NetworkKind::Mainnet),
        Err(PqLookupError::TooLong(MAX_LENGTH + 1))
    );
}

#[test]
fn parse_refuses_a_long_string_before_decoding_it() {
    let _init_guard = zebra_test::init();

    assert_eq!(
        parse(&"a".repeat(MAX_LENGTH + 1), NetworkKind::Mainnet),
        Err(PqLookupError::TooLong(MAX_LENGTH + 1))
    );
}

#[test]
fn parse_refuses_a_mixed_case_string() {
    let _init_guard = zebra_test::init();

    let canonical = encode(NetworkKind::Mainnet, BONSAI, &[7; 32]);
    assert_eq!(
        parse(&mixed_case(&canonical), NetworkKind::Mainnet),
        Err(PqLookupError::MixedCase)
    );
}

#[test]
fn parse_refuses_invalid_padding_bits() {
    let _init_guard = zebra_test::init();

    let canonical = encode(NetworkKind::Mainnet, BONSAI, &[7; 32]);
    // The 51-byte encoding leaves 2 padding bits in the last 5-bit group. Setting the
    // lowest bit makes them non-zero.
    let nonzero = respell(&canonical, |groups| {
        let last = groups.pop().unwrap();
        groups.push(Fe32::try_from(last.to_u8() | 1).unwrap());
    });
    // One more group makes 7 padding bits.
    let too_many = respell(&canonical, |groups| groups.push(Fe32::Q));
    for spelling in [nonzero, too_many] {
        assert_eq!(
            parse(&spelling, NetworkKind::Mainnet),
            Err(PqLookupError::InvalidPadding)
        );
    }
}

#[test]
fn parse_refuses_a_string_that_is_not_a_unified_address() {
    let _init_guard = zebra_test::init();

    assert_eq!(
        parse("t1Hsc1LR8yKnbbe3twRp88p6vFfC5t7DLbs", NetworkKind::Mainnet),
        Err(PqLookupError::InvalidAddress(ParseError::NotUnified))
    );
    assert_eq!(
        parse(
            "tpq1qpyqsjygeyy5nzw2pf9g4jctfw9ucrzv3nxs6nvdec8yark0pa8clsffmksu",
            NetworkKind::Mainnet
        ),
        Err(PqLookupError::InvalidAddress(ParseError::UnknownPrefix(
            "tpq".to_owned()
        )))
    );
    // `zcash_address` without the `nu8` cfg accepts a 32-byte item with typecode 0x04.
    let short_receiver = encode_raw("tu", &item(0x04, &[7; 32]));
    assert!(matches!(
        parse(&short_receiver, NetworkKind::Mainnet),
        Err(PqLookupError::InvalidAddress(ParseError::InvalidEncoding(
            _
        )))
    ));
}

#[test]
fn parse_refuses_another_networks_string() {
    let _init_guard = zebra_test::init();

    for found in NETWORKS {
        let canonical = encode(found, BONSAI, &[7; 32]);
        for expected in NETWORKS.into_iter().filter(|network| *network != found) {
            assert_eq!(
                parse(&canonical, expected),
                Err(PqLookupError::WrongNetwork { expected, found })
            );
        }
    }
}

#[test]
fn parse_refuses_a_revision_0_address() {
    let _init_guard = zebra_test::init();

    // `zcash_address` decodes this address: ZIP 273 only forbids producing a Revision 0
    // address with a PQ P2SH receiver. This lookup still needs Revision 2.
    let mut raw = item(0x03, &[3; 43]);
    raw.extend(pq_item(BONSAI, &[7; 32]));
    let revision_0 = encode_raw("u", &raw);
    assert!(unified::Address::decode(&revision_0).is_ok());
    assert_eq!(
        parse(&revision_0, NetworkKind::Mainnet),
        Err(PqLookupError::NotRevision2)
    );
}

#[test]
fn parse_refuses_any_data_item_beside_the_receiver() {
    let _init_guard = zebra_test::init();

    let pq = pq_item(BONSAI, &[7; 32]);
    let p2pkh = item(0x00, &[1; 20]);
    let orchard = item(0x03, &[3; 43]);
    // F4Jumble needs at least 38 bytes, so an address with one item needs 22 bytes of
    // item encoding.
    let unknown = item(0x05, &[5; 20]);
    for raw in [
        [p2pkh.clone(), pq.clone()].concat(),
        [orchard, pq.clone()].concat(),
        [pq, unknown.clone()].concat(),
        p2pkh,
        unknown,
    ] {
        assert_eq!(
            parse(&encode_raw("tu", &raw), NetworkKind::Mainnet),
            Err(PqLookupError::NotSinglePqP2shReceiver)
        );
    }
}

#[test]
fn errors_name_the_rule() {
    let _init_guard = zebra_test::init();

    let error = PqLookupError::InvalidAddress(ParseError::NotUnified);
    assert!(std::error::Error::source(&error).is_some());
    assert!(error.to_string().contains("Bech32m"));
    assert_eq!(
        PqLookupError::TooLong(MAX_LENGTH + 1).to_string(),
        "Lookup string is 257 bytes long, more than the maximum of 256"
    );
}

#[test]
fn lock_returns_a_lock_only_for_a_defined_scheme() {
    let _init_guard = zebra_test::init();

    let lookup = |scheme| {
        parse(
            &encode(NetworkKind::Mainnet, scheme, &[7; 32]),
            NetworkKind::Mainnet,
        )
        .expect("every scheme byte parses")
    };

    assert_eq!(
        lookup(BONSAI).lock(),
        Some(PqLock {
            format: PqFormat::ZERO,
            scheme: PqScheme::BONSAI,
            commitment: [7; 32],
        })
    );
    for scheme in [0, 2, 7, 0xFF] {
        assert_eq!(lookup(scheme).lock(), None, "scheme {scheme}");
    }
}

#[test]
fn encode_lock_writes_the_canonical_string_of_a_format_0_lock() {
    let _init_guard = zebra_test::init();

    let lock = |format, scheme| PqLock {
        format: PqFormat::from_u8(format),
        scheme: PqScheme::from_u8(scheme),
        commitment: [9; 32],
    };

    for network in NETWORKS {
        for scheme in [BONSAI, 7] {
            assert_eq!(
                encode_lock(network, &lock(0, scheme)),
                Some(encode(network, scheme, &[9; 32]))
            );
        }
        assert_eq!(encode_lock(network, &lock(1, BONSAI)), None);
    }
}

#[test]
fn has_lookup_prefix_accepts_only_the_tu_prefixes() {
    let _init_guard = zebra_test::init();

    for network in NETWORKS {
        let lookup = encode(network, BONSAI, &[7; 32]);
        for spelling in [lookup.clone(), lookup.to_uppercase(), mixed_case(&lookup)] {
            assert!(has_lookup_prefix(&spelling), "{spelling}");
        }
        // A corrupted lookup string keeps its prefix, so a caller reports why `parse`
        // refuses it.
        assert!(has_lookup_prefix(&lookup[..lookup.len() - 10]));
    }

    for other in [
        "",
        "tu",
        "tutest",
        "tux1",
        "tü1",
        "t1Hsc1LR8yKnbbe3twRp88p6vFfC5t7DLbs",
        "t3Vz22vK5z2LcKEdg16Yv4FFneEL1zg9ojd",
        "tmRGc4CD1UyUdbSJmTUzcB6oDqk4qUaHnnh",
        "tex1s2rt77ggv6q989lr49rkgzmh5slsksa9khdgte",
        "tpq1qpyqsjygeyy5nzw2pf9g4jctfw9ucrzv3nxs6nvdec8yark0pa8clsffmksu",
        "zu18hep7vt3t8agmltdp3h5gavs5yxs6m7pmsph97zdh550j5t59au5a3ett57sfmj6u0r8srqg6wcjgsyxkc0zder7",
        "u15uquc8ds7gnqetlzvtddgwps7ppzmfw6xtrxqwjvfekncmcy573gqm6nl3anatwdse2ed2p85xc65vkk2vuamacn",
    ] {
        assert!(!has_lookup_prefix(other), "{other}");
    }
}
