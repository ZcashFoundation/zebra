//! An async task that regularly updates the peer cache on disk from the current address book.

use std::{io, time::Duration};

use futures::FutureExt;
use tokio::time::sleep;
use tower::ServiceExt;

use crate::{
    address_book_updater::{AddressBookRequest, AddressBookResponse, AddressBookService},
    constants::{DNS_LOOKUP_TIMEOUT, MAX_PEER_DISK_CACHE_SIZE, PEER_DISK_CACHE_UPDATE_INTERVAL},
    meta_addr::MetaAddr,
    BoxError, Config,
};

/// An ongoing task that regularly caches the current peers to disk, based on `config`.
#[instrument(skip(config, address_book_service))]
pub async fn peer_cache_updater(
    config: Config,
    mut address_book_service: AddressBookService,
) -> Result<(), BoxError> {
    let initial_interval = initial_update_interval(&config).await;

    // Wait until we've queried DNS and (hopefully) sent peers to the address book.
    sleep(initial_interval).await;

    let mut wrote_cache = false;

    loop {
        // Ignore errors because updating the cache is optional.
        // Errors are already logged by the functions we're calling.
        let first_update = !wrote_cache;
        wrote_cache |= update_peer_cache_once(&config, &mut address_book_service, first_update)
            .await
            .unwrap_or(false);

        // Right after a cold start, the address book can still be empty at the first attempt,
        // and the cache is only written once there are cacheable peers. Unsuccessful retries
        // keep the fixed `DNS_LOOKUP_TIMEOUT * 4` delay so short crawl intervals don't spin.
        let interval = if wrote_cache {
            PEER_DISK_CACHE_UPDATE_INTERVAL
        } else {
            DNS_LOOKUP_TIMEOUT * 4
        };

        sleep(interval).await;
    }
}

/// Returns how long to wait before the first peer cache update attempt.
///
/// When no peer cache file exists on disk yet, shortens the initial wait to at most
/// `config.crawl_new_peer_interval` so newly started nodes can populate the initial cache promptly.
/// When a peer cache file already exists (or its existence cannot be verified), keeps the full
/// `DNS_LOOKUP_TIMEOUT * 4` delay so discovery settles before overwriting cached fallback peers.
async fn initial_update_interval(config: &Config) -> Duration {
    let default_delay = DNS_LOOKUP_TIMEOUT * 4;

    let Some(peer_cache_file) = config.cache_dir.peer_cache_file_path(&config.network) else {
        return default_delay;
    };

    if tokio::fs::try_exists(peer_cache_file).await.unwrap_or(true) {
        default_delay
    } else {
        default_delay.min(config.crawl_new_peer_interval)
    }
}

/// Caches the current cacheable peers to disk, based on `config`.
///
/// Returns `true` if the cache was written, and `false` if the cacheable peer list was empty,
/// keeping any previous cache.
pub async fn update_peer_cache_once(
    config: &Config,
    address_book_service: &mut AddressBookService,
    first_update: bool,
) -> io::Result<bool> {
    // Choose the cache members before the unordered set discards their preference order.
    let peer_list: std::collections::HashSet<_> = cacheable_peers(address_book_service)
        .await?
        .into_iter()
        .take(MAX_PEER_DISK_CACHE_SIZE)
        .map(|meta_addr| meta_addr.addr)
        .collect();
    let has_peers = !peer_list.is_empty();

    config.write_peer_cache(peer_list, first_update).await?;

    Ok(has_peers)
}

/// Returns a list of cacheable peers from the address book updater task.
async fn cacheable_peers(
    address_book_service: &mut AddressBookService,
) -> io::Result<Vec<MetaAddr>> {
    // Correctness: box the request future, so its captured types don't leak
    // into generic callers (rustc's async Send inference struggles with
    // boxed trait objects inside generic spawned tasks).
    match address_book_service
        .oneshot(AddressBookRequest::CacheablePeers)
        .boxed()
        .await
    {
        Ok(AddressBookResponse::Peers(peers)) => Ok(peers),
        Ok(_) => unreachable!("CacheablePeers requests always return Peers"),
        Err(error) => Err(io::Error::other(format!(
            "error requesting cacheable peers, is Zebra shutting down? {error}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CacheDir;

    #[tokio::test]
    async fn initial_update_interval_respects_cache_file_presence() {
        let default_delay = DNS_LOOKUP_TIMEOUT * 4;
        let short_crawl = Duration::from_secs(1);

        let tempdir = tempfile::tempdir().expect("tempdir creation succeeds");
        let enabled_cache_dir = CacheDir::custom_path(tempdir.path());

        let config_without_cache = Config {
            cache_dir: enabled_cache_dir.clone(),
            crawl_new_peer_interval: short_crawl,
            ..Config::default()
        };
        assert_eq!(
            initial_update_interval(&config_without_cache).await,
            short_crawl
        );

        let cache_file = enabled_cache_dir
            .peer_cache_file_path(&config_without_cache.network)
            .expect("enabled cache dir returns peer cache file path");
        std::fs::create_dir_all(
            cache_file
                .parent()
                .expect("peer cache file path has parent directory"),
        )
        .expect("cache parent directory creation succeeds");
        std::fs::write(&cache_file, b"").expect("cache file creation succeeds");

        assert_eq!(
            initial_update_interval(&config_without_cache).await,
            default_delay
        );

        let config_default_crawl = Config {
            cache_dir: CacheDir::custom_path(
                tempfile::tempdir()
                    .expect("tempdir creation succeeds")
                    .path(),
            ),
            ..Config::default()
        };
        assert_eq!(
            initial_update_interval(&config_default_crawl).await,
            default_delay
        );

        let config_disabled_cache = Config {
            cache_dir: CacheDir::disabled(),
            crawl_new_peer_interval: short_crawl,
            ..Config::default()
        };
        assert_eq!(
            initial_update_interval(&config_disabled_cache).await,
            default_delay
        );
    }
}
