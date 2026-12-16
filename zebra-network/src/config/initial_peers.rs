//! Parsing and validation for the initial peer lists in the network config.

use std::{
    fmt,
    net::{Ipv6Addr, SocketAddr},
};

use indexmap::IndexSet;
use serde::{de, Deserialize, Deserializer};
use zebra_chain::parameters::Network;

use super::is_default_initial_peer;

/// Deserializes a peer list from a sequence, or from a comma-separated string,
/// because environment variables cannot express a TOML array.
///
/// Peer addresses never contain commas. Entries are trimmed and empty ones
/// dropped, so padding and trailing commas are harmless.
pub(super) fn deserialize_peer_list<'de, D>(deserializer: D) -> Result<IndexSet<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct PeerListVisitor;

    impl<'de> de::Visitor<'de> for PeerListVisitor {
        type Value = IndexSet<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("a list of peer addresses, or a comma-separated string of them")
        }

        fn visit_str<E>(self, peers: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(peers
                .split(',')
                .map(str::trim)
                .filter(|peer| !peer.is_empty())
                .map(String::from)
                .collect())
        }

        fn visit_seq<A>(self, peers: A) -> Result<Self::Value, A::Error>
        where
            A: de::SeqAccess<'de>,
        {
            let peers: Vec<String> =
                Vec::deserialize(de::value::SeqAccessDeserializer::new(peers))?;

            Ok(peers
                .iter()
                .map(|peer| peer.trim())
                .filter(|peer| !peer.is_empty())
                .map(String::from)
                .collect())
        }
    }

    deserializer.deserialize_any(PeerListVisitor)
}

/// Returns an error naming the first malformed peer that Zebra would resolve on `network`.
///
/// Only checks the peers that `Config::initial_peer_hostnames()` resolves, so the
/// unused list and public seeds on Regtest still load as they did before.
pub(super) fn validate_initial_peers(
    network: &Network,
    initial_mainnet_peers: &IndexSet<String>,
    initial_testnet_peers: &IndexSet<String>,
) -> Result<(), String> {
    let (field_name, peers) = match network {
        Network::Mainnet => ("initial_mainnet_peers", initial_mainnet_peers),
        Network::Testnet(_) => ("initial_testnet_peers", initial_testnet_peers),
    };

    match peers
        .iter()
        .filter(|peer| !(network.is_regtest() && is_default_initial_peer(peer)))
        .find(|peer| !is_valid_peer_addr(peer))
    {
        Some(peer) => Err(format!(
            "invalid peer {peer:?} in {field_name}; Hint: peers must be an IPv4 address, \
             IPv6 address (with brackets), or DNS name, followed by a port"
        )),
        None => Ok(()),
    }
}

/// Returns true if `peer` has the `host:port` shape that peer resolution accepts.
///
/// This doesn't resolve DNS names, so a well-formed name can still fail to resolve.
fn is_valid_peer_addr(peer: &str) -> bool {
    // The resolver splits at the last `:`, so it accepts an unbracketed IPv6
    // address followed by a port, which older configs use. A portless IPv6
    // address leaves a host that isn't a complete address, so it's rejected.
    peer.parse::<SocketAddr>().is_ok()
        || peer.rsplit_once(':').is_some_and(|(host, port)| {
            let is_dns_name = !host.is_empty()
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'));

            (is_dns_name || host.parse::<Ipv6Addr>().is_ok()) && port.parse::<u16>().is_ok()
        })
}
