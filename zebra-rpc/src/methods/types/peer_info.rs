//! An array of [`PeerInfo`] is the output of the `getpeerinfo` RPC method.

use derive_getters::Getters;
use derive_new::new;
use zebra_network::{types::MetaAddr, PeerSocketAddr};

/// Item of the `getpeerinfo` response
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, Getters, new)]
#[allow(clippy::too_many_arguments)]
pub struct PeerInfo {
    /// The IP address and port of the peer
    #[getter(copy)]
    pub(crate) addr: PeerSocketAddr,

    /// The services offered, as a zero-padded 16-character hex string
    pub(crate) services: String,

    /// The time in seconds since epoch of the last message received from this peer
    pub(crate) lastrecv: u32,

    /// Inbound (true) or Outbound (false)
    pub(crate) inbound: bool,

    /// The ban score for misbehavior
    pub(crate) banscore: u32,

    /// The peer's user agent string (e.g. "/Zebra:2.1.0/" or "/MagicBean:5.8.0/"). It keeps only
    /// the ASCII letters, digits and ` .-/:` of the agent the peer sent, as zcashd's does.
    pub(crate) subver: String,

    /// The negotiated protocol version
    pub(crate) version: u32,

    /// The connection state (e.g. "connected", "never_connected", "failed", "connecting")
    pub(crate) connection_state: String,

    /// The round-trip ping time in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pingtime: Option<f64>,

    /// The wait time on a ping response in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pingwait: Option<f64>,
}

/// Response type for the `getpeerinfo` RPC method.
pub type GetPeerInfoResponse = Vec<PeerInfo>;

/// Returns `user_agent` with only its ASCII letters, digits and ` .-/:`, as zcashd prints
/// `subver` (`SAFE_CHARS_SUBVERSION`). Peers write their own user agents, so this removes quotes,
/// escapes, control and bidirectional characters, and JSON never needs to escape the result.
pub(crate) fn clean_subver(user_agent: &str) -> String {
    user_agent
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '-' | '/' | ':'))
        .collect()
}

impl PeerInfo {
    /// Builds a [`PeerInfo`] from an address book entry and the misbehavior
    /// score of its peer group.
    ///
    /// `banscore` comes from the address book rather than the [`MetaAddr`],
    /// because misbehavior is tracked per peer group — one IPv4 address, or one
    /// IPv6 `/64` subnet — not per individual address.
    pub fn from_meta_addr(meta_addr: MetaAddr, banscore: u32) -> Self {
        let services = meta_addr
            .services()
            .map(|s| format!("{:016x}", s.bits()))
            .unwrap_or_else(|| "0000000000000000".to_string());

        let lastrecv = meta_addr.last_seen().map(|t| t.timestamp()).unwrap_or(0);

        let connection_state = meta_addr.last_connection_state().to_string();

        let subver = clean_subver(meta_addr.user_agent().unwrap_or(""));

        let version = meta_addr.negotiated_version().map(|v| v.0).unwrap_or(0);

        Self {
            addr: meta_addr.addr(),
            services,
            lastrecv,
            inbound: meta_addr.is_inbound(),
            banscore,
            subver,
            version,
            connection_state,
            pingtime: meta_addr.rtt().map(|d| d.as_secs_f64()),
            pingwait: meta_addr.ping_sent_at().map(|t| t.elapsed().as_secs_f64()),
        }
    }
}

impl Default for PeerInfo {
    fn default() -> Self {
        Self {
            addr: PeerSocketAddr::unspecified(),
            services: "0000000000000000".to_string(),
            lastrecv: 0,
            inbound: false,
            banscore: 0,
            subver: String::new(),
            version: 0,
            connection_state: String::new(),
            pingtime: None,
            pingwait: None,
        }
    }
}
