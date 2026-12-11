//! Types used in the `getnodeaddresses` RPC method.

use derive_getters::Getters;
use derive_new::new;

use zebra_chain::serialization::DateTime32;
use zebra_network::{types::MetaAddr, AddressBookSnapshot, PeerSocketAddr};

use super::peer_info::clean_subver;

/// Response to a `getnodeaddresses` RPC request.
///
/// `Verbose` comes first because an untagged enum decodes into the first variant that fits:
/// [`NodeAddress`] does not deny unknown fields, so a verbose answer would also decode as a
/// default one. A default answer lacks `connection_state`, so it falls through to `Default`.
/// An empty list has no fields to tell them apart, so it decodes as `Verbose`.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum GetNodeAddressesResponse {
    /// Every address book entry, with its state (`verbose=true`).
    Verbose(Vec<BookEntry>),

    /// The whole pool of addresses that this node gossips, with bitcoind's fields.
    Default(Vec<NodeAddress>),
}

/// An address that this node gossips, with bitcoind's `getnodeaddresses` fields.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize, Getters, new)]
pub struct NodeAddress {
    /// The time the address was last seen, in seconds since the epoch, rounded down as gossip
    /// rounds it.
    pub(crate) time: u32,

    /// The services the address offers, as an integer.
    pub(crate) services: u64,

    /// The IP address.
    pub(crate) address: String,

    /// The port.
    pub(crate) port: u16,

    /// The network of the address: `ipv4` or `ipv6`.
    pub(crate) network: String,
}

impl NodeAddress {
    /// Builds a [`NodeAddress`] from an address book entry that [`MetaAddr::sanitize`] returned.
    pub(crate) fn from_sanitized(meta_addr: &MetaAddr) -> Self {
        let addr = meta_addr.addr();

        Self {
            time: meta_addr
                .last_seen()
                .expect("sanitize() drops entries without a last seen time")
                .timestamp(),
            services: meta_addr
                .services()
                .expect("sanitize() drops entries without services")
                .bits(),
            address: addr.ip().to_string(),
            port: addr.port(),
            network: address_network(addr).to_string(),
        }
    }
}

/// An address book entry, as `getnodeaddresses` lists it with `verbose=true`.
///
/// The first five fields are those of [`NodeAddress`]. Times are in seconds since the epoch.
/// Fields that are unknown or unset are left out.
#[serde_with::skip_serializing_none]
#[allow(clippy::too_many_arguments)]
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize, Getters, new)]
pub struct BookEntry {
    /// The time the address was last seen: `last_response`, or `untrusted_last_seen` when there
    /// is none.
    pub(crate) time: Option<u32>,

    /// The services the address offers, as an integer. They are unknown for addresses from the
    /// config or the DNS seeders, until a handshake.
    pub(crate) services: Option<u64>,

    /// The IP address.
    pub(crate) address: String,

    /// The port. If `inbound` is true, it is the port the peer connected from.
    pub(crate) port: u16,

    /// The network of the address: `ipv4` or `ipv6`.
    pub(crate) network: String,

    /// The connection state, as `getpeerinfo` prints it: `connected` (a handshake succeeded and
    /// nothing has failed since), `never_connected`, `failed` or `connecting`.
    pub(crate) connection_state: String,

    /// Whether an inbound connection created the entry.
    pub(crate) inbound: bool,

    /// Where this node learned the address: `inbound`, `gossiped` from a peer's `addr` message
    /// or handshake, or `initial` from the config, the DNS seeders, the peer cache or `addnode`.
    pub(crate) source: String,

    /// The time of the last message from the peer, from this node's clock.
    pub(crate) last_response: Option<u32>,

    /// The last seen time that a peer claimed for the address, which can be skewed or crafted.
    pub(crate) untrusted_last_seen: Option<u32>,

    /// The time of the last outbound connection attempt.
    pub(crate) last_attempt: Option<u32>,

    /// The time of the last failed attempt or closed connection.
    pub(crate) last_failure: Option<u32>,

    /// The peer's user agent from its last handshake, with only its ASCII letters, digits and
    /// ` .-/:`, as zcashd prints `subver`.
    pub(crate) subver: Option<String>,

    /// The protocol version negotiated in the last handshake.
    pub(crate) version: Option<u32>,
}

impl BookEntry {
    /// Builds a [`BookEntry`] from an entry of `snapshot`, which converts its monotonic times.
    pub(crate) fn from_snapshot_entry(
        meta_addr: &MetaAddr,
        snapshot: &AddressBookSnapshot,
    ) -> Self {
        let addr = meta_addr.addr();

        // Only gossip and handshakes set an untrusted last seen time, and later changes keep it.
        let source = if meta_addr.is_inbound() {
            "inbound"
        } else if meta_addr.untrusted_last_seen().is_some() {
            "gossiped"
        } else {
            "initial"
        };

        // A wall clock time before the epoch or after 2106 is left out. Monotonic times can only
        // reach those times if the clocks are wildly wrong.
        let wall_timestamp = |instant| {
            DateTime32::try_from(snapshot.wall_time(instant))
                .ok()
                .map(|time| time.timestamp())
        };

        Self {
            time: meta_addr.last_seen().map(|time| time.timestamp()),
            services: meta_addr.services().map(|services| services.bits()),
            address: addr.ip().to_string(),
            port: addr.port(),
            network: address_network(addr).to_string(),
            connection_state: meta_addr.last_connection_state().to_string(),
            inbound: meta_addr.is_inbound(),
            source: source.to_string(),
            last_response: meta_addr.last_response().map(|time| time.timestamp()),
            untrusted_last_seen: meta_addr.untrusted_last_seen().map(|time| time.timestamp()),
            last_attempt: meta_addr.last_attempt().and_then(wall_timestamp),
            last_failure: meta_addr.last_failure().and_then(wall_timestamp),
            subver: meta_addr.user_agent().map(clean_subver),
            version: meta_addr.negotiated_version().map(|version| version.0),
        }
    }
}

/// Returns the `getnodeaddresses` network of `addr`: `ipv4` or `ipv6`.
///
/// Address book entries are canonical, so IPv4-mapped IPv6 addresses are already IPv4.
pub(crate) fn address_network(addr: PeerSocketAddr) -> &'static str {
    if addr.is_ipv4() {
        "ipv4"
    } else {
        "ipv6"
    }
}
