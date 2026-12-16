//! Tests for peer address redaction.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

use super::PeerSocketAddr;

fn redacted(addr: &str) -> String {
    addr.parse::<PeerSocketAddr>()
        .expect("test addresses are valid socket addresses")
        .to_string()
}

/// Splits `<prefix>.<addr>:<port>` into its prefix and address tags.
fn v6_tags(redacted: &str) -> (String, String) {
    let (tags, _port) = redacted
        .rsplit_once(':')
        .expect("IPv6 addresses are shown as <prefix>.<addr>:<port>");
    let (prefix, addr) = tags
        .split_once('.')
        .expect("IPv6 addresses have a prefix tag and an address tag");

    (prefix.to_string(), addr.to_string())
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[test]
fn redacted_ipv4_format() {
    let _init_guard = zebra_test::init();

    let shown = redacted("192.0.2.10:8233");
    let (tag, port) = shown
        .split_once(':')
        .expect("IPv4 addresses are shown as <tag>:<port>");

    assert!(is_lower_hex(tag, 12), "unexpected tag in {shown}");
    assert_eq!(port, "8233");
}

#[test]
fn redacted_ipv6_format() {
    let _init_guard = zebra_test::init();

    let shown = redacted("[2001:db8:1:2:3:4:5:6]:65535");
    let (prefix, addr) = v6_tags(&shown);

    assert!(
        is_lower_hex(&prefix, 12),
        "unexpected prefix tag in {shown}"
    );
    assert!(is_lower_hex(&addr, 8), "unexpected address tag in {shown}");
    assert!(shown.ends_with(":65535"));

    // This is the longest output, and must fit the formatting buffer.
    assert_eq!(shown.len(), 27);
}

#[test]
fn redacted_tags_are_stable_and_ignore_the_port() {
    let _init_guard = zebra_test::init();

    let v4 = redacted("192.0.2.10:8233");
    assert_eq!(v4, redacted("192.0.2.10:8233"));
    assert_eq!(
        v4.replace(":8233", ":1"),
        redacted("192.0.2.10:1"),
        "only the port changes"
    );

    let v6 = redacted("[2001:db8::1]:8233");
    assert_eq!(v6, redacted("[2001:db8::1]:8233"));
    assert_eq!(v6.replace(":8233", ":1"), redacted("[2001:db8::1]:1"));
}

#[test]
fn redacted_ipv4_addresses_differ() {
    let _init_guard = zebra_test::init();

    assert_ne!(redacted("192.0.2.10:8233"), redacted("192.0.2.11:8233"));
}

#[test]
fn redacted_ipv4_mapped_is_shown_as_ipv4() {
    let _init_guard = zebra_test::init();

    let plain = PeerSocketAddr::from(SocketAddr::new(Ipv4Addr::new(192, 0, 2, 10).into(), 8233));
    let mapped = PeerSocketAddr::from(SocketAddr::new(
        Ipv4Addr::new(192, 0, 2, 10).to_ipv6_mapped().into(),
        8233,
    ));

    assert_eq!(plain.to_string(), mapped.to_string());
}

#[test]
fn redacted_ipv6_shares_prefix_tag_within_a_64() {
    let _init_guard = zebra_test::init();

    let (prefix_a, addr_a) = v6_tags(&redacted("[2001:db8:0:1::1]:8233"));
    let (prefix_b, addr_b) = v6_tags(&redacted("[2001:db8:0:1:ffff::2]:8233"));
    let (prefix_c, _) = v6_tags(&redacted("[2001:db8:0:2::1]:8233"));

    assert_eq!(prefix_a, prefix_b, "same /64, same prefix tag");
    assert_ne!(
        addr_a, addr_b,
        "different hosts in a /64 are distinguishable"
    );
    assert_ne!(
        prefix_a, prefix_c,
        "different /64s get different prefix tags"
    );
}

#[test]
fn redacted_ipv6_interface_id_does_not_link_prefixes() {
    let _init_guard = zebra_test::init();

    let a: Ipv6Addr = "2001:db8:0:1::1".parse().unwrap();
    let b: Ipv6Addr = "2001:db8:0:2::1".parse().unwrap();

    let (_, addr_a) = v6_tags(&PeerSocketAddr::from(SocketAddr::new(a.into(), 1)).to_string());
    let (_, addr_b) = v6_tags(&PeerSocketAddr::from(SocketAddr::new(b.into(), 1)).to_string());

    assert_ne!(
        addr_a, addr_b,
        "a shared interface ID gets a different tag per prefix"
    );
}

#[test]
fn redacted_debug_and_padding() {
    let _init_guard = zebra_test::init();

    let addr: PeerSocketAddr = "192.0.2.10:8233".parse().unwrap();
    let shown = addr.to_string();

    assert_eq!(format!("{addr:?}"), shown);
    assert_eq!(format!("{addr:>40}"), format!("{shown:>40}"));
}
