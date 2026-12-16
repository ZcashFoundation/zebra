//! An atomic snapshot of recent outbound responders and older bootstrap addresses.

use std::{
    collections::HashSet,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};

use zebra_chain::common::atomic_write;

use crate::{constants::MAX_PEER_DISK_CACHE_SIZE, BanList, PeerSocketAddr};

#[derive(Debug, Default)]
pub(crate) struct PeerCache {
    pub(crate) primary: HashSet<PeerSocketAddr>,
    pub(crate) fallback: HashSet<PeerSocketAddr>,
}

impl PeerCache {
    // Older versions skip unparseable lines and can still use every address.
    const FALLBACK_MARKER: &'static str = "# fallback";

    pub(super) fn read(file: &Path) -> io::Result<Self> {
        // Even a full cache of IPv6 socket addresses fits in 8 KiB. Bound reads of
        // manually edited files and never parse a port truncated at the byte limit.
        const MAX_BYTES: u64 = 8 * 1024;
        let mut reader = File::open(file)?.take(MAX_BYTES + 1);
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        if reader.limit() == 0 {
            bytes.truncate(bytes.iter().rposition(|&b| b == b'\n').unwrap_or(0));
        }
        Ok(Self::parse(&bytes))
    }

    pub(super) fn persist(
        file: PathBuf,
        mut primary: HashSet<PeerSocketAddr>,
        fallback_bans: Option<BanList>,
    ) -> io::Result<(PathBuf, usize)> {
        if primary.len() > MAX_PEER_DISK_CACHE_SIZE {
            primary = primary.into_iter().take(MAX_PEER_DISK_CACHE_SIZE).collect();
        }
        let mut peers = Self {
            primary,
            ..Self::default()
        };
        if let Some(bans) = fallback_bans.filter(|_| peers.len() < MAX_PEER_DISK_CACHE_SIZE) {
            match Self::read(&file) {
                Ok(previous) => peers.keep_fallback(previous, &bans),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        let file =
            atomic_write(file, peers.serialize().as_bytes())?.map_err(|error| error.error)?;
        Ok((file, peers.len()))
    }

    pub(super) fn len(&self) -> usize {
        self.primary.len() + self.fallback.len()
    }

    pub(super) fn into_all(mut self) -> HashSet<PeerSocketAddr> {
        self.primary.extend(self.fallback);
        self.primary
    }

    fn parse(data: &[u8]) -> Self {
        let mut peers = Self::default();
        let mut fallback = false;
        for line in String::from_utf8_lossy(data).lines() {
            if line == Self::FALLBACK_MARKER {
                fallback = true;
                continue;
            }
            match line.parse() {
                Ok(addr) if !fallback => {
                    peers.primary.insert(addr);
                }
                Ok(addr) if !peers.primary.contains(&addr) => {
                    peers.fallback.insert(addr);
                }
                Ok(_) => {}
                Err(error) => info!(?error, "invalid peer address in cached peer list, skipping"),
            }
            if peers.len() == MAX_PEER_DISK_CACHE_SIZE {
                break;
            }
        }
        peers
    }

    fn keep_fallback(&mut self, previous: Self, bans: &BanList) {
        // Prefer peers that responded at the previous refresh over older fallbacks.
        self.fallback = previous
            .primary
            .into_iter()
            .chain(previous.fallback)
            .filter(|addr| !self.primary.contains(addr) && !bans.is_banned(addr.ip()))
            .take(MAX_PEER_DISK_CACHE_SIZE - self.primary.len())
            .collect();
    }

    fn serialize(&self) -> String {
        // Sort each set to avoid disclosing connection order.
        let sorted = |peers: &HashSet<PeerSocketAddr>| {
            let mut lines: Vec<_> = peers
                .iter()
                .map(|addr| addr.remove_socket_addr_privacy().to_string())
                .collect();
            lines.sort_unstable();
            lines
        };
        let mut lines = sorted(&self.primary);
        if !self.fallback.is_empty() {
            lines.push(Self::FALLBACK_MARKER.to_owned());
            lines.extend(sorted(&self.fallback));
        }
        lines.join("\n")
    }
}
