//! Wrappers for peer addresses which hide sensitive user and node operator details in logs and
//! metrics.

use std::{
    fmt::{self, Write as _},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    ops::{Deref, DerefMut},
    str::FromStr,
    sync::LazyLock,
};

use rand::{rngs::SysRng, TryRng as _};
use siphasher::sip::SipHasher24;

#[cfg(any(test, feature = "proptest-impl"))]
use proptest_derive::Arbitrary;

#[cfg(test)]
mod tests;

/// The keyed hash that turns peer IP addresses into the tags printed in logs.
///
/// We redact IPs for privacy, but we still want to log them for debugging,
/// so we hash them using this. It is a keyed hash to avoid trivially reversing
/// the hashes with a lookup table.
///
/// SipHash-2-4 is a pseudorandom function designed for short inputs, so tagging
/// an address costs tens of nanoseconds.
static IP_TAG_HASHER: LazyLock<SipHasher24> = LazyLock::new(|| {
    let mut key = [0; 16];
    SysRng
        .try_fill_bytes(&mut key)
        .expect("Zebra's supported platforms all have an OS random source, and `rand::rng()` also panics without one");

    SipHasher24::new_with_key(&key)
});

/// A stack buffer that holds one formatted [`PeerSocketAddr`], so that
/// formatting doesn't allocate.
struct RedactedAddrBuf {
    bytes: [u8; Self::CAPACITY],
    len: usize,
}

impl RedactedAddrBuf {
    /// Fits the longest output, `<12 hex>.<8 hex>:65535` (27 bytes).
    const CAPACITY: usize = 32;

    fn new() -> Self {
        Self {
            bytes: [0; Self::CAPACITY],
            len: 0,
        }
    }

    /// Returns the formatted text. Only whole `str`s are written, so the
    /// buffer is always valid UTF-8.
    fn as_str(&self) -> Result<&str, fmt::Error> {
        let bytes = self.bytes.get(..self.len).ok_or(fmt::Error)?;
        std::str::from_utf8(bytes).map_err(|_| fmt::Error)
    }
}

impl fmt::Write for RedactedAddrBuf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self.len.checked_add(s.len()).ok_or(fmt::Error)?;
        self.bytes
            .get_mut(self.len..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(s.as_bytes());
        self.len = end;

        Ok(())
    }
}

/// A thin wrapper for [`SocketAddr`] which hides peer IP addresses in logs and metrics.
///
/// Its `Display` and `Debug` replace the IP address with tags from a keyed
/// hash, and keep the port:
///
/// - IPv4: `<address tag>:<port>`
/// - IPv6: `<prefix tag>.<address tag>:<port>`, where the prefix tag is the
///   hash of the address's `/64` prefix. Addresses in the same `/64` share
///   a prefix tag, which matches how Zebra limits connections and bans peers
///   (see [`connection_limit_key`](crate::connection_limit_key)).
///
/// IPv4-mapped IPv6 addresses are shown as IPv4. Tags are only stable within
/// one run of the process. Use [`PeerSocketAddr::remove_socket_addr_privacy`]
/// when the real address is needed.
#[derive(
    Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(transparent)]
#[cfg_attr(any(test, feature = "proptest-impl"), derive(Arbitrary))]
#[derive(schemars::JsonSchema)]
pub struct PeerSocketAddr(SocketAddr);

impl fmt::Debug for PeerSocketAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for PeerSocketAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buf = RedactedAddrBuf::new();

        // Tags are truncated to keep log lines short. Collisions only make
        // two peers look alike in the logs: 48 bits makes them unlikely among
        // millions of addresses, and 32 bits among the few hosts in one `/64`.
        //
        // The port is usually not sensitive, and it's useful for debugging.
        match self.ip().to_canonical() {
            IpAddr::V4(ip) => write!(
                buf,
                "{:012x}:{}",
                IP_TAG_HASHER.hash(&ip.octets()) >> 16,
                self.port(),
            )?,
            IpAddr::V6(ip) => {
                let octets = ip.octets();

                // The second tag hashes the whole address rather than the lower
                // 64 bits alone. Otherwise a common interface ID like `::1`
                // would get the same tag in every prefix, which links peers
                // across prefixes and makes the most frequent tag guessable.
                write!(
                    buf,
                    "{:012x}.{:08x}:{}",
                    IP_TAG_HASHER.hash(&octets[..8]) >> 16,
                    IP_TAG_HASHER.hash(&octets) >> 32,
                    self.port(),
                )?
            }
        }

        f.pad(buf.as_str()?)
    }
}

impl FromStr for PeerSocketAddr {
    type Err = <SocketAddr as FromStr>::Err;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.parse()?))
    }
}

impl<S> From<S> for PeerSocketAddr
where
    S: Into<SocketAddr>,
{
    fn from(value: S) -> Self {
        Self(value.into())
    }
}

impl Deref for PeerSocketAddr {
    type Target = SocketAddr;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for PeerSocketAddr {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl PeerSocketAddr {
    /// Returns an unspecified `PeerSocketAddr`, which can't be used for outbound connections.
    pub fn unspecified() -> Self {
        Self(SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0))
    }

    /// Return the underlying [`SocketAddr`], which allows sensitive peer address information to
    /// be printed and logged.
    pub fn remove_socket_addr_privacy(&self) -> SocketAddr {
        **self
    }

    /// Returns true if the inner [`SocketAddr`]'s IP is the localhost IP.
    pub fn is_localhost(&self) -> bool {
        let ip = self.0.ip();
        ip == Ipv4Addr::LOCALHOST || ip == Ipv6Addr::LOCALHOST
    }
}
